use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use plugah_domain::{Envelope, Plan};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[cfg(test)]
mod tests;
mod transitions;

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
pub struct Store {
    jobs: mpsc::Sender<Job>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub revision: u32,
    pub state: String,
    pub created_ms: i64,
    pub deadline_ms: i64,
    pub spent_micros: i64,
    pub reserved_micros: i64,
    pub active_attempts: usize,
    pub plan: Plan,
    pub tasks: BTreeMap<String, TaskRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskRecord {
    pub state: String,
    pub work_attempts: u32,
    pub review_attempts: u32,
    pub artifact: Option<String>,
    pub artifact_revision: Option<u32>,
    pub draft: Option<String>,
    pub feedback: Option<String>,
    pub ready_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: i64,
    pub run_id: String,
    pub revision: u32,
    pub time_ms: i64,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Work,
    Review,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Review => "review",
        }
    }
    fn ready(self) -> &'static str {
        match self {
            Self::Work => "pending",
            Self::Review => "review",
        }
    }
    fn active(self) -> &'static str {
        match self {
            Self::Work => "working",
            Self::Review => "reviewing",
        }
    }
}

pub(crate) struct Dispatch {
    pub envelope: Envelope,
    pub phase: Phase,
    pub backend: String,
    pub route: Option<String>,
    pub reserve_micros: i64,
    pub ready_ms: i64,
    pub expires_ms: i64,
    pub global_limit: usize,
    pub backend_limit: usize,
    pub run_limit: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reserved {
    Yes,
    Changed,
    Capacity,
    Budget,
}

pub(crate) struct Finished {
    pub attempt_id: String,
    pub actual_micros: i64,
    pub estimated: bool,
    pub outcome: Outcome,
    pub duration_ms: u64,
    pub tokens: Option<(u64, u64)>,
}

pub(crate) enum Outcome {
    Accepted {
        artifact: String,
        report: Option<Envelope>,
    },
    Draft {
        artifact: String,
        report: Envelope,
    },
    Rejected {
        feedback: String,
    },
    Failed {
        reason: String,
        retry_at_ms: Option<i64>,
    },
}

#[derive(Default)]
pub(crate) struct Capacity {
    pub total: usize,
    pub runs: BTreeMap<String, usize>,
    pub backends: BTreeMap<String, usize>,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

pub(crate) fn after(now: i64, millis: u64) -> i64 {
    now.saturating_add(i64::try_from(millis).unwrap_or(i64::MAX))
}

pub fn coordinator_lock(state_dir: &Path) -> Result<File> {
    fs::create_dir_all(state_dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("coordinator.lock"))?;
    file.try_lock().context("another coordinator owns this state directory; use submit, status, events, or the service API")?;
    Ok(file)
}

impl Store {
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)?;
        let conn = Connection::open(state.join("plugah.sqlite3"))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        let (jobs, mut queue) = mpsc::channel::<Job>(128);
        std::thread::Builder::new()
            .name("plugah-sqlite".into())
            .spawn(move || {
                let mut conn = conn;
                while let Some(job) = queue.blocking_recv() {
                    job(&mut conn);
                }
            })?;
        Ok(Self { jobs })
    }

    pub(crate) async fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (reply, result) = oneshot::channel();
        self.jobs
            .send(Box::new(move |db| {
                let _ = reply.send(job(db));
            }))
            .await
            .map_err(|_| anyhow::anyhow!("database worker stopped"))?;
        result
            .await
            .context("database worker dropped the operation")?
    }

    pub(crate) async fn submit(&self, plan: Plan, max_runs: usize) -> Result<String> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            check_queue(&tx, max_runs)?;
            let now = now_ms();
            let id = Uuid::new_v4().to_string();
            tx.execute("INSERT INTO runs (id, revision, state, created_ms, deadline_ms, soft_micros, hard_micros)
                VALUES (?1, 1, 'active', ?2, ?3, ?4, ?5)", params![id, now, after(now, plan.limits.deadline_secs * 1000),
                plan.brief.budget.soft_micros, plan.brief.budget.hard_micros])?;
            insert_plan(&tx, &id, 1, &plan, now)?;
            event(&tx, &id, 1, "run_created", json!({"title":plan.brief.title,"task_count":plan.organization.tasks.len()}))?;
            tx.commit()?;
            Ok(id)
        }).await
    }

    pub async fn snapshot(&self, id: &str) -> Result<Option<Snapshot>> {
        let id = id.to_owned();
        self.call(move |db| {
            let tx = db.transaction()?;
            snapshot(&tx, &id)
        })
        .await
    }

    pub(crate) async fn bind_provider_mode(&self, mode: &'static str) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT OR IGNORE INTO settings VALUES ('provider_mode',?1)",[mode])?;
            let saved: String = tx.query_row("SELECT value FROM settings WHERE key='provider_mode'",[],|row|row.get(0))?;
            ensure!(saved == mode,"state is configured for {saved} runs; load its configuration or use a different state directory");
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn archived_plan(&self, id: &str, revision: u32) -> Result<Option<Plan>> {
        let id = id.to_owned();
        self.call(move |db| {
            let body: Option<String> = db
                .query_row(
                    "SELECT document FROM plans WHERE run_id=?1 AND revision=?2",
                    params![id, revision],
                    |row| row.get(0),
                )
                .optional()?;
            body.map(|body| serde_json::from_str(&body).map_err(Into::into))
                .transpose()
        })
        .await
    }

    pub async fn events(&self, id: &str, after: i64, limit: usize) -> Result<Vec<Event>> {
        let id = id.to_owned();
        self.call(move |db| {
            let mut stmt = db.prepare_cached("SELECT seq, revision, time_ms, kind, data FROM events WHERE run_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3")?;
            let mut rows = stmt.query(params![id, after.max(0), limit.clamp(1, 256) as u32])?;
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                events.push(Event { seq: row.get(0)?, run_id: id.clone(), revision: row.get(1)?, time_ms: row.get(2)?,
                    kind: row.get(3)?, data: serde_json::from_str(&row.get::<_, String>(4)?)? });
            }
            Ok(events)
        }).await
    }

    pub async fn cancel(&self, id: &str) -> Result<bool> {
        self.stop(id, "cancelled").await
    }

    pub(crate) async fn stop(&self, id: &str, reason: &'static str) -> Result<bool> {
        let id = id.to_owned();
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (revision, state): (u32, String) = tx.query_row("SELECT revision,state FROM runs WHERE id=?1", [&id], |r| Ok((r.get(0)?,r.get(1)?)))
                .optional()?.context("unknown run")?;
            if state != "active" { return Ok(false); }
            let final_state = if reason == "cancelled" { "cancelled" } else { "failed" };
            tx.execute("UPDATE runs SET state=?2 WHERE id=?1", params![id,final_state])?;
            tx.execute("UPDATE tasks SET state=?2, attempt_id=NULL, updated_ms=?3, feedback=?4 WHERE run_id=?1
                AND state IN ('pending','working','review','reviewing')", params![id, final_state,now_ms(),reason])?;
            event(&tx, &id, revision, "run_stopped", json!({"reason":reason,"state":final_state}))?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    pub(crate) async fn reorg(
        &self,
        id: &str,
        expected_revision: u32,
        plan: Plan,
        max_runs: usize,
    ) -> Result<u32> {
        let id = id.to_owned();
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let old = snapshot(&tx, &id)?.context("unknown run")?;
            ensure!(old.revision == expected_revision, "revision conflict: current revision is {}", old.revision);
            ensure!(old.state != "cancelled", "a cancelled run cannot be revised");
            if old.state != "active" { check_queue(&tx, max_runs)?; }
            ensure!(old.spent_micros.saturating_add(old.reserved_micros) <= plan.brief.budget.hard_micros,
                "new hard cap is below settled and reserved cost");
            for (task, record) in &old.tasks {
                if record.state != "accepted" { continue; }
                ensure!(plan.organization.task(task) == old.plan.organization.task(task), "accepted task {task} is immutable");
            }
            let revision = expected_revision.checked_add(1).context("revision overflow")?;
            let now = now_ms();
            tx.execute("UPDATE runs SET revision=?2,state='active',deadline_ms=?3,soft_micros=?4,hard_micros=?5 WHERE id=?1",
                params![id,revision,after(now,plan.limits.deadline_secs * 1000),plan.brief.budget.soft_micros,plan.brief.budget.hard_micros])?;
            tx.execute("DELETE FROM tasks WHERE run_id=?1 AND state<>'accepted'", [&id])?;
            insert_plan(&tx, &id, revision, &plan, now)?;
            let prior: BTreeSet<_> = old.plan.organization.tasks.iter().map(|task| &task.id).collect();
            let added: Vec<_> = plan.organization.tasks.iter().map(|task| &task.id).filter(|id| !prior.contains(id)).collect();
            let removed: Vec<_> = prior.iter().filter(|id| plan.organization.task(id).is_none()).collect();
            let changed: Vec<_> = plan.organization.tasks.iter().filter(|task| old.plan.organization.task(&task.id).is_some_and(|old| old != *task))
                .map(|task| &task.id).collect();
            let draining: u32 = tx.query_row("SELECT count(*) FROM attempts WHERE run_id=?1 AND status='active'", [&id], |row| row.get(0))?;
            event(&tx, &id, revision, "plan_revised", json!({"previous_revision":expected_revision,"added":added,"removed":removed,
                "changed":changed,"draining_attempts":draining}))?;
            finalize(&tx, &id, revision)?;
            tx.commit()?;
            Ok(revision)
        }).await
    }

    pub(crate) async fn active_runs(&self, only: Option<&str>) -> Result<Vec<Snapshot>> {
        let only = only.map(str::to_owned);
        self.call(move |db| {
            let tx = db.transaction()?;
            let ids = {
                let mut stmt = tx.prepare_cached("SELECT id FROM runs WHERE state='active' AND (?1 IS NULL OR id=?1) ORDER BY created_ms,id")?;
                stmt.query_map([only], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            ids.iter().map(|id| snapshot(&tx, id)?.context("active run disappeared")).collect()
        }).await
    }

    pub(crate) async fn capacity(&self) -> Result<Capacity> {
        self.call(|db| {
            let mut capacity = Capacity::default();
            let mut stmt = db.prepare_cached("SELECT run_id,backend,count(*) FROM attempts WHERE status='active' GROUP BY run_id,backend")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let count = row.get::<_, u32>(2)? as usize;
                capacity.total += count;
                *capacity.runs.entry(row.get(0)?).or_default() += count;
                *capacity.backends.entry(row.get(1)?).or_default() += count;
            }
            Ok(capacity)
        }).await
    }

    pub async fn artifact_ids(&self) -> Result<HashSet<String>> {
        self.call(|db| {
            let mut stmt =
                db.prepare_cached("SELECT artifact FROM attempts WHERE artifact IS NOT NULL")?;
            Ok(stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?)
        })
        .await
    }
}

fn check_queue(tx: &Transaction<'_>, max_runs: usize) -> Result<()> {
    let count: u32 = tx.query_row(
        "SELECT count(*) FROM runs WHERE state='active'",
        [],
        |row| row.get(0),
    )?;
    ensure!((count as usize) < max_runs, "active run queue is full");
    Ok(())
}

fn insert_plan(
    tx: &Transaction<'_>,
    run: &str,
    revision: u32,
    plan: &Plan,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO plans VALUES (?1,?2,?3)",
        params![run, revision, serde_json::to_string(plan)?],
    )?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO tasks (run_id,id,state,ready_ms,updated_ms) VALUES (?1,?2,'pending',?3,?3)
        ON CONFLICT (run_id,id) DO NOTHING",
    )?;
    for task in &plan.organization.tasks {
        stmt.execute(params![run, task.id, now])?;
    }
    Ok(())
}

fn snapshot(db: &Connection, id: &str) -> Result<Option<Snapshot>> {
    let raw = db.query_row("SELECT r.revision,r.state,r.created_ms,r.deadline_ms,r.spent_micros,r.reserved_micros,p.document,
        (SELECT count(*) FROM attempts a WHERE a.run_id=r.id AND a.status='active')
        FROM runs r JOIN plans p ON p.run_id=r.id AND p.revision=r.revision WHERE r.id=?1", [id], |row| {
        Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get::<_, String>(6)?,row.get::<_, u32>(7)?))
    }).optional()?;
    let Some((
        revision,
        state,
        created_ms,
        deadline_ms,
        spent_micros,
        reserved_micros,
        document,
        active_attempts,
    )) = raw
    else {
        return Ok(None);
    };
    let mut stmt = db.prepare_cached("SELECT id,state,work_attempts,review_attempts,artifact,artifact_revision,draft,feedback,ready_ms,updated_ms
        FROM tasks WHERE run_id=?1 ORDER BY id")?;
    let tasks = stmt
        .query_map([id], |r| {
            Ok((
                r.get(0)?,
                TaskRecord {
                    state: r.get(1)?,
                    work_attempts: r.get(2)?,
                    review_attempts: r.get(3)?,
                    artifact: r.get(4)?,
                    artifact_revision: r.get(5)?,
                    draft: r.get(6)?,
                    feedback: r.get(7)?,
                    ready_ms: r.get(8)?,
                    updated_ms: r.get(9)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Snapshot {
        id: id.to_owned(),
        revision,
        state,
        created_ms,
        deadline_ms,
        spent_micros,
        reserved_micros,
        active_attempts: active_attempts as usize,
        plan: serde_json::from_str(&document)?,
        tasks,
    }))
}

fn event(tx: &Transaction<'_>, run: &str, revision: u32, kind: &str, data: Value) -> Result<()> {
    tx.execute(
        "INSERT INTO events (run_id,revision,time_ms,kind,data) VALUES (?1,?2,?3,?4,?5)",
        params![run, revision, now_ms(), kind, data.to_string()],
    )?;
    Ok(())
}

fn finalize(tx: &Transaction<'_>, run: &str, revision: u32) -> Result<()> {
    let (state, total, done): (String, i64, i64) = tx.query_row(
        "SELECT r.state, count(t.id),
        count(CASE WHEN t.state IN ('accepted','failed','blocked','cancelled') THEN 1 END)
        FROM runs r JOIN tasks t ON t.run_id=r.id WHERE r.id=?1 GROUP BY r.id",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if state != "active" || total != done {
        return Ok(());
    }
    let accepted: i64 = tx.query_row(
        "SELECT count(*) FROM tasks WHERE run_id=?1 AND state='accepted'",
        [run],
        |row| row.get(0),
    )?;
    let outcome = if accepted == total {
        "succeeded"
    } else {
        "failed"
    };
    tx.execute(
        "UPDATE runs SET state=?2 WHERE id=?1",
        params![run, outcome],
    )?;
    event(
        tx,
        run,
        revision,
        "run_finished",
        json!({"state":outcome,"accepted":accepted,"total":total}),
    )
}
