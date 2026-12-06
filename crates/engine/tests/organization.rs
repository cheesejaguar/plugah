use std::time::Duration;

use anyhow::Result;
use plugah_domain::{Address, Envelope, MessageKind, Operation, validate_value};
use plugah_engine::{
    config::Config,
    planning::{inventory, inventory_plan},
    runtime::{Control, Coordinator, evaluate},
};
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::watch;

#[test]
fn hierarchy_and_dependencies_are_validated_independently() -> Result<()> {
    let plan = inventory(4, "default", true)?;
    plan.validate()?;
    let mut invalid = plan.clone();
    invalid.organization.roles[1].manager = Some("worker-01".into());
    assert!(
        invalid
            .validate()
            .unwrap_err()
            .to_string()
            .contains("reporting cycle")
    );
    let mut invalid = plan.clone();
    invalid.organization.tasks[0]
        .dependencies
        .push("summary".into());
    assert!(
        invalid
            .validate()
            .unwrap_err()
            .to_string()
            .contains("task dependency cycle")
    );
    let mut invalid = plan.clone();
    invalid.organization.tasks[0].operation = Operation::Tool {
        name: "inventory.inspect".into(),
    };
    assert!(
        invalid
            .validate()
            .unwrap_err()
            .to_string()
            .contains("lacks capability")
    );
    let mut invalid = plan.clone();
    invalid.organization.tasks[0].contract.output_schema =
        json!({"$ref":"https://example.invalid/schema"});
    assert!(invalid.validate().is_err());

    let task = &plan.organization.tasks[0];
    let mut envelope = Envelope {
        id: "msg".into(),
        run_id: "run".into(),
        revision: 1,
        task_id: task.id.clone(),
        attempt_id: "attempt".into(),
        sender: Address::Role("lead".into()),
        recipient: Address::Role(task.owner.clone()),
        deadline_ms: 0,
        kind: MessageKind::Assignment,
    };
    assert!(plan.organization.authorize(task, &envelope).is_err());
    envelope.sender = Address::Role("team-1".into());
    plan.organization.authorize(task, &envelope)?;
    assert!(
        validate_value(
            &task.contract.output_schema,
            &json!({"sku":"wrong","difference":0,"recount":false})
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chains_complete_at_1_8_32_and_64_agents_with_tools_and_reviews() -> Result<()> {
    for count in [1, 8, 32, 64] {
        let dir = tempdir()?;
        let control = Control::open(dir.path(), Config::fixture(4))?;
        let coordinator = Coordinator::start(dir.path(), control.clone())?;
        assert!(Coordinator::start(dir.path(), control.clone()).is_err());
        let id = control
            .submit(inventory_plan(count, "default", true, count == 8)?)
            .await?;
        let (_keep, rx) = watch::channel(false);
        tokio::time::timeout(Duration::from_secs(30), coordinator.drive(Some(&id), rx)).await??;
        let run = control.store.snapshot(&id).await?.unwrap();
        assert_eq!(run.state, "succeeded");
        assert_eq!(run.active_attempts, 0);
        let value = control
            .artifacts
            .read(run.tasks["summary"].artifact.as_deref().unwrap())?;
        assert_eq!(value["checked"], count);
        assert_eq!(
            value["recount_skus"].as_array().unwrap().len(),
            count - count / 3
        );
        let progress = evaluate(&run, &control.artifacts)?;
        assert_eq!(progress.teams["lead"]["accepted"], count + 1);
        assert!(progress.key_results.iter().all(|result| result.met));
        let events = control.store.events(&id, 0, 10).await?;
        assert!(events.iter().any(|event| event.kind == "dispatched"));
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_rotates_between_runs_sharing_one_backend() -> Result<()> {
    let path = tempdir()?;
    let control = Control::open(path.path(), Config::fixture(1))?;
    let first = control.submit(inventory(4, "default", false)?).await?;
    let second = control.submit(inventory(4, "default", false)?).await?;
    let coordinator = Coordinator::start(path.path(), control.clone())?;
    let (stop, rx) = watch::channel(false);
    let worker = tokio::spawn(coordinator.drive(None, rx));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let a = control.store.snapshot(&first).await?.unwrap();
            let b = control.store.snapshot(&second).await?.unwrap();
            if a.state == "succeeded" && b.state == "succeeded" {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    stop.send(true)?;
    worker.await??;
    let mut dispatches = control.store.events(&first, 0, 100).await?;
    dispatches.extend(control.store.events(&second, 0, 100).await?);
    dispatches.retain(|event| event.kind == "dispatched");
    dispatches.sort_by_key(|event| event.seq);
    assert_ne!(dispatches[0].run_id, dispatches[1].run_id);
    assert_eq!(dispatches.len(), 10);
    Ok(())
}
