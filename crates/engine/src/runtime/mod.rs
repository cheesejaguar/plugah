use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use plugah_domain::{Operation, Plan};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinSet,
};

use crate::{
    artifacts::Artifacts,
    config::Config,
    provider::Providers,
    store::{Capacity, Finished, Reserved, Snapshot, Store, coordinator_lock, now_ms},
    tools,
};

mod execute;
mod forecast;
mod metrics;
mod schedule;

pub use forecast::{Forecast, estimate};
pub use metrics::{Progress, evaluate};
use schedule::{Candidate, Selection, candidates};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct Control {
    pub store: Store,
    pub artifacts: Artifacts,
    pub config: Arc<Config>,
    wake: Arc<Notify>,
}

impl Control {
    pub fn open(state: &Path, config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            store: Store::open(state)?,
            artifacts: Artifacts::open(state)?,
            config: Arc::new(config),
            wake: Arc::new(Notify::new()),
        })
    }

    pub fn validate_plan(&self, plan: &Plan) -> Result<Forecast> {
        plan.validate()?;
        for task in &plan.organization.tasks {
            if let Operation::Tool { name } = &task.operation {
                ensure!(
                    tools::TOOL_NAMES.contains(&name.as_str()),
                    "unknown capability {name} for task {}",
                    task.id
                );
            }
        }
        estimate(&self.config, plan)
    }

    pub async fn submit(&self, plan: Plan) -> Result<String> {
        self.validate_plan(&plan)?;
        self.bind_provider_mode().await?;
        let id = self.store.submit(plan, self.config.max_runs).await?;
        self.wake.notify_one();
        Ok(id)
    }

    pub async fn reorg(&self, run: &str, revision: u32, plan: Plan) -> Result<u32> {
        self.validate_plan(&plan)?;
        self.bind_provider_mode().await?;
        let revision = self
            .store
            .reorg(run, revision, plan, self.config.max_runs)
            .await?;
        self.wake.notify_one();
        Ok(revision)
    }

    pub async fn cancel(&self, run: &str) -> Result<bool> {
        let result = self.store.cancel(run).await?;
        self.wake.notify_one();
        Ok(result)
    }

    pub async fn collect_artifacts(&self, state: &Path) -> Result<usize> {
        let _lock = coordinator_lock(state)?;
        self.artifacts.collect(&self.store.artifact_ids().await?)
    }

    async fn bind_provider_mode(&self) -> Result<()> {
        let live = self.config.backends.values().any(|backend| {
            matches!(
                backend.provider,
                crate::config::ProviderKind::Bifrost { .. }
            )
        });
        self.store
            .bind_provider_mode(if live { "bifrost" } else { "fixture" })
            .await
    }
}

pub struct Coordinator {
    control: Control,
    providers: Arc<Providers>,
    _lock: std::fs::File,
}

impl Coordinator {
    pub fn start(state: &Path, control: Control) -> Result<Self> {
        let lock = coordinator_lock(state)?;
        let providers = Arc::new(Providers::new(&control.config)?);
        Ok(Self {
            control,
            providers,
            _lock: lock,
        })
    }

    /// Drives every active run, or a single run when the CLI owns the coordinator.
    pub async fn drive(
        self,
        only: Option<&str>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        self.control.bind_provider_mode().await?;
        let mut workers = JoinSet::new();
        let (reports, mut inbox) = mpsc::channel(self.control.config.max_active);
        let mut last_run = None;
        let mut last_team = BTreeMap::<String, String>::new();
        let mut stopping = false;
        loop {
            while let Some(result) = workers.try_join_next() {
                result.context("agent task crashed; its lease will be recovered")?;
            }
            while let Ok(report) = inbox.try_recv() {
                self.settle(report).await?;
            }
            stopping |= *shutdown.borrow();
            if stopping && workers.is_empty() {
                return Ok(());
            }

            if !stopping {
                self.control.store.expire(now_ms()).await?;
                let capacity = self.control.store.capacity().await?;
                if let Some(id) = only {
                    let snapshot = self
                        .control
                        .store
                        .snapshot(id)
                        .await?
                        .context("unknown run")?;
                    if snapshot.state != "active"
                        && !capacity.runs.contains_key(id)
                        && workers.is_empty()
                    {
                        return Ok(());
                    }
                }
                let runs = self.control.store.active_runs(only).await?;
                last_team.retain(|id, _| runs.iter().any(|run| &run.id == id));
                if workers.len() < self.control.config.max_active
                    && self
                        .dispatch_one(
                            &runs,
                            &capacity,
                            &mut last_run,
                            &mut last_team,
                            &mut workers,
                            &reports,
                        )
                        .await?
                {
                    continue;
                }
            }

            tokio::select! {
                Some(report) = inbox.recv() => self.settle(report).await?,
                Some(result) = workers.join_next(), if !workers.is_empty() => { result.context("agent task crashed; its lease will be recovered")?; }
                changed = shutdown.changed(), if !stopping => { stopping = changed.is_err() || *shutdown.borrow(); }
                _ = self.control.wake.notified(), if !stopping => {}
                _ = tokio::time::sleep(POLL_INTERVAL), if !stopping => {}
            }
        }
    }

    async fn settle(&self, report: Finished) -> Result<()> {
        tracing::debug!(attempt = %report.attempt_id, elapsed_ms = report.duration_ms, "agent reported");
        self.control.store.complete(report).await
    }

    async fn dispatch_one(
        &self,
        runs: &[Snapshot],
        capacity: &Capacity,
        last_run: &mut Option<(i64, String)>,
        last_team: &mut BTreeMap<String, String>,
        workers: &mut JoinSet<()>,
        reports: &mpsc::Sender<Finished>,
    ) -> Result<bool> {
        let start = last_run.as_ref().map_or(0, |last| {
            runs.partition_point(|run| (run.created_ms, &run.id) <= (last.0, &last.1))
        });
        for run in runs[start..].iter().chain(&runs[..start]) {
            let now = now_ms();
            if now >= run.deadline_ms {
                return self
                    .control
                    .store
                    .stop(&run.id, "run deadline reached")
                    .await;
            }
            if capacity.total >= self.control.config.max_active
                || capacity.runs.get(&run.id).copied().unwrap_or(0) >= run.plan.limits.max_active
            {
                continue;
            }
            for candidate in candidates(run, now, last_team.get(&run.id).map(String::as_str)) {
                let team = candidate.team.clone();
                let id = candidate.task.id.clone();
                match self.prepare(run, candidate, capacity).await? {
                    Selection::Wait => continue,
                    Selection::Blocked(reason) => {
                        return self
                            .control
                            .store
                            .block(&run.id, run.revision, &id, reason)
                            .await;
                    }
                    Selection::Ready(dispatch, work) => {
                        let attempt = dispatch.envelope.attempt_id.clone();
                        match self.control.store.reserve(*dispatch).await? {
                            Reserved::Yes => {
                                let providers = self.providers.clone();
                                let artifacts = self.control.artifacts.clone();
                                let outbox = reports.clone();
                                workers.spawn(async move {
                                    let report =
                                        execute::perform(*work, providers, artifacts).await;
                                    let _ = outbox.send(report).await;
                                });
                                tracing::debug!(run = %run.id, task = %id, %attempt, "agent dispatched");
                                *last_run = Some((run.created_ms, run.id.clone()));
                                last_team.insert(run.id.clone(), team);
                                return Ok(true);
                            }
                            Reserved::Capacity | Reserved::Budget | Reserved::Changed => continue,
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    async fn prepare(
        &self,
        run: &Snapshot,
        candidate: Candidate<'_>,
        capacity: &Capacity,
    ) -> Result<Selection> {
        schedule::prepare(&self.control, run, candidate, capacity).await
    }
}
