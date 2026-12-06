mod api;

use std::{
    fs::File,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use plugah_domain::{Brief, Budget, Discovery, Limits, MAX_DOCUMENT_BYTES, Organization, Plan};
use plugah_engine::{
    config::Config,
    planning::{Stage, inventory_plan, proposal_run},
    runtime::{Control, Coordinator, Progress, evaluate},
    store::Snapshot,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use tokio::sync::watch;

#[derive(Parser)]
#[command(version, about = "Run a durable organization of AI agents")]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "PLUGAH_STATE_DIR",
        default_value = ".runs/plugah-rust"
    )]
    state_dir: PathBuf,
    #[arg(long, global = true, env = "PLUGAH_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Generate a deterministic inventory plan.
    Fixture(Inventory),
    /// Run the inventory organization with the configured provider.
    Demo(Inventory),
    /// Ask discovery questions about a project brief.
    Discover(Proposal),
    /// Propose and validate an organization for a project brief.
    Plan(Proposal),
    /// Estimate worst-case model usage and cost for a plan.
    Estimate { plan: PathBuf },
    /// Submit a plan for the running coordinator.
    Submit { plan: PathBuf },
    /// Submit a plan and drive it to completion locally.
    Run { plan: PathBuf },
    /// Resume a previously submitted or interrupted run locally.
    Resume { run: String },
    /// Inspect a run or print an archived plan revision.
    Status {
        run: String,
        #[arg(long)]
        revision: Option<u32>,
    },
    /// Replay or follow persisted run events.
    Events {
        run: String,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long)]
        follow: bool,
    },
    /// Stop assigning work and let in-flight attempts settle.
    Cancel { run: String },
    /// Validate and apply a replacement plan to unfinished work.
    Reorg {
        run: String,
        plan: PathBuf,
        #[arg(long)]
        expected_revision: u32,
    },
    /// Print an accepted task artifact.
    Artifact { run: String, task: String },
    /// Remove files without an accepted or draft attempt reference.
    Collect,
    /// Run the coordinator and authenticated HTTP API on loopback.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8090")]
        bind: SocketAddr,
    },
}

#[derive(Args)]
struct Inventory {
    #[arg(long, default_value_t = 32)]
    agents: usize,
    #[arg(long, default_value = "default")]
    route: String,
    #[arg(long)]
    review: bool,
    #[arg(long)]
    tools: bool,
    #[arg(long, default_value_t = 0)]
    hard_micros: i64,
    #[arg(long)]
    soft_micros: Option<i64>,
}

impl Inventory {
    fn plan(&self) -> Result<Plan> {
        let mut plan = inventory_plan(self.agents, &self.route, self.review, self.tools)?;
        plan.brief.budget = Budget {
            hard_micros: self.hard_micros,
            soft_micros: self.soft_micros.unwrap_or(self.hard_micros),
        };
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Args)]
struct Proposal {
    brief: PathBuf,
    #[arg(long, default_value = "default")]
    route: String,
    #[arg(long, default_value_t = 0)]
    planning_budget_micros: i64,
    #[arg(long)]
    max_output_tokens: Option<u32>,
    #[arg(long, default_value_t = 4)]
    agents: usize,
    #[arg(long, default_value_t = 8)]
    max_active: usize,
    #[arg(long, default_value_t = 900)]
    deadline_secs: u64,
}

#[derive(Serialize)]
pub(crate) struct RunView {
    #[serde(flatten)]
    pub run: Snapshot,
    pub progress: Progress,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let Cli {
        state_dir,
        config,
        command,
    } = Cli::parse();
    if let Command::Fixture(inventory) = command {
        return print(&inventory.plan()?);
    }
    let config = config
        .map(read::<Config>)
        .transpose()?
        .unwrap_or_else(|| Config::fixture(4));
    let control = Control::open(&state_dir, config)?;
    match command {
        Command::Fixture(_) => unreachable!(),
        Command::Demo(inventory) => run(&state_dir, control, inventory.plan()?).await,
        Command::Discover(args) => propose(&state_dir, control, args, Stage::Discovery).await,
        Command::Plan(args) => propose(&state_dir, control, args, Stage::Planning).await,
        Command::Estimate { plan } => {
            let plan = read(plan)?;
            print(&control.validate_plan(&plan)?)
        }
        Command::Run { plan } => run(&state_dir, control, read(plan)?).await,
        Command::Submit { plan } => print(&json!({"run_id":control.submit(read(plan)?).await?})),
        Command::Resume { run } => {
            let coordinator = Coordinator::start(&state_dir, control.clone())?;
            drive(coordinator, &run).await?;
            report(&control, &run).await
        }
        Command::Status {
            run,
            revision: Some(revision),
        } => print(
            &control
                .store
                .archived_plan(&run, revision)
                .await?
                .context("unknown plan revision")?,
        ),
        Command::Status {
            run,
            revision: None,
        } => print(&view(&control, &run).await?),
        Command::Events { run, after, follow } => events(&control, &run, after, follow).await,
        Command::Cancel { run } => {
            print(&json!({"run_id":run,"cancelled":control.cancel(&run).await?}))
        }
        Command::Reorg {
            run,
            plan,
            expected_revision,
        } => {
            let revision = control.reorg(&run, expected_revision, read(plan)?).await?;
            print(&json!({"run_id":run,"revision":revision}))
        }
        Command::Artifact { run, task } => print(&artifact(&control, &run, &task).await?),
        Command::Collect => print(&json!({"removed":control.collect_artifacts(&state_dir).await?})),
        Command::Serve { bind } => api::serve(&state_dir, control, bind).await,
    }
}

fn read<T: DeserializeOwned>(path: PathBuf) -> Result<T> {
    let input = File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let mut bytes = Vec::new();
    input
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DOCUMENT_BYTES,
        "{} exceeds size limit",
        path.display()
    );
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

fn print(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn run(state: &Path, control: Control, plan: Plan) -> Result<()> {
    let coordinator = Coordinator::start(state, control.clone())?;
    let id = control.submit(plan).await?;
    eprintln!("Run {id}");
    drive(coordinator, &id).await?;
    report(&control, &id).await
}

async fn report(control: &Control, run: &str) -> Result<()> {
    let view = view(control, run).await?;
    print(&view)?;
    ensure!(
        view.run.state == "succeeded",
        "run {run} is {}",
        view.run.state
    );
    Ok(())
}

async fn propose(state: &Path, control: Control, args: Proposal, stage: Stage) -> Result<()> {
    let brief: Brief = read(args.brief)?;
    let budget = Budget {
        soft_micros: args.planning_budget_micros,
        hard_micros: args.planning_budget_micros,
    };
    ensure!((1..=64).contains(&args.agents), "agents must be 1–64");
    let limits = Limits {
        max_active: args.max_active,
        deadline_secs: args.deadline_secs,
    };
    limits.validate()?;
    let tokens = args.max_output_tokens.unwrap_or(match stage {
        Stage::Discovery => 512,
        Stage::Planning => 8_192,
    });
    let proposal = proposal_run(
        &brief,
        budget,
        &args.route,
        control.config.routes.keys().cloned().collect(),
        stage,
        tokens,
        args.agents,
    )?;
    let coordinator = Coordinator::start(state, control.clone())?;
    let id = control.submit(proposal).await?;
    eprintln!("Proposal run {id}");
    drive(coordinator, &id).await?;
    let value = artifact(&control, &id, "proposal")
        .await
        .context("proposal failed; see run events for the reason")?;
    match stage {
        Stage::Discovery => print(&serde_json::from_value::<Discovery>(value)?),
        Stage::Planning => {
            let organization: Organization = serde_json::from_value(value)
                .context("model proposal did not match the organization schema")?;
            let plan = Plan {
                brief,
                limits,
                organization,
            };
            control.validate_plan(&plan)?;
            print(&plan)
        }
    }
}

async fn drive(coordinator: Coordinator, id: &str) -> Result<()> {
    let (sender, receiver) = watch::channel(false);
    let signal = tokio::spawn(async move {
        wait_for_signal().await;
        eprintln!("Finishing in-flight work. Resume this run to dispatch remaining tasks.");
        let _ = sender.send(true);
    });
    let result = coordinator.drive(Some(id), receiver).await;
    signal.abort();
    result
}

pub(crate) async fn wait_for_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

pub(crate) async fn view(control: &Control, id: &str) -> Result<RunView> {
    let run = control.store.snapshot(id).await?.context("unknown run")?;
    let artifacts = control.artifacts.clone();
    tokio::task::spawn_blocking(move || {
        Ok(RunView {
            progress: evaluate(&run, &artifacts)?,
            run,
        })
    })
    .await?
}

pub(crate) async fn artifact(control: &Control, id: &str, task: &str) -> Result<serde_json::Value> {
    let run = control.store.snapshot(id).await?.context("unknown run")?;
    let artifact = run
        .tasks
        .get(task)
        .and_then(|task| task.artifact.clone())
        .with_context(|| format!("no accepted artifact for task {task}"))?;
    let artifacts = control.artifacts.clone();
    tokio::task::spawn_blocking(move || artifacts.read(&artifact)).await?
}

async fn events(control: &Control, id: &str, mut after: i64, follow: bool) -> Result<()> {
    ensure!(after >= 0, "event cursor cannot be negative");
    if control.store.snapshot(id).await?.is_none() {
        bail!("unknown run");
    }
    loop {
        let page = control.store.events(id, after, 256).await?;
        if page.is_empty() {
            if !follow {
                return Ok(());
            }
            if terminal(control, id).await? && control.store.events(id, after, 1).await?.is_empty()
            {
                return Ok(());
            }
            tokio::select! { _ = tokio::signal::ctrl_c() => return Ok(()), _ = tokio::time::sleep(Duration::from_millis(100)) => {} }
        }
        for event in page {
            after = event.seq;
            println!("{}", serde_json::to_string(&event)?);
        }
    }
}

pub(crate) async fn terminal(control: &Control, id: &str) -> Result<bool> {
    Ok(control
        .store
        .snapshot(id)
        .await?
        .is_none_or(|run| run.state != "active" && run.active_attempts == 0))
}
