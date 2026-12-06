use anyhow::Result;
use plugah_domain::{Address, Budget, Envelope, MessageKind};
use serde_json::json;
use tempfile::tempdir;
use uuid::Uuid;

use crate::{artifacts::Artifacts, planning::inventory};

use super::{Dispatch, Finished, Outcome, Phase, Reserved, Store, after, now_ms};

fn reserve(run: &str, task: &str, revision: u32, micros: i64, expires: i64) -> Dispatch {
    let attempt = Uuid::new_v4().to_string();
    Dispatch {
        envelope: Envelope {
            id: Uuid::new_v4().to_string(),
            run_id: run.into(),
            revision,
            task_id: task.into(),
            attempt_id: attempt,
            sender: Address::Coordinator,
            recipient: Address::Role("worker".into()),
            deadline_ms: expires,
            kind: MessageKind::Assignment,
        },
        phase: Phase::Work,
        backend: "local".into(),
        route: Some("default".into()),
        reserve_micros: micros,
        ready_ms: now_ms(),
        expires_ms: expires,
        global_limit: 8,
        backend_limit: 8,
        run_limit: 8,
    }
}

fn finish(attempt: &str, artifact: &str, actual: i64) -> Finished {
    Finished {
        attempt_id: attempt.into(),
        actual_micros: actual,
        estimated: false,
        duration_ms: 0,
        tokens: None,
        outcome: Outcome::Accepted {
            artifact: artifact.into(),
            report: None,
        },
    }
}

#[tokio::test]
async fn concurrent_reservations_cannot_overspend_and_duplicate_returns_charge_once() -> Result<()>
{
    let temp = tempdir()?;
    let store = Store::open(temp.path())?;
    let other = Store::open(temp.path())?;
    let artifacts = Artifacts::open(temp.path())?;
    let mut plan = inventory(2, "default", false)?;
    plan.brief.budget = Budget {
        soft_micros: 50,
        hard_micros: 100,
    };
    let id = store.submit(plan, 8).await?;
    let until = after(now_ms(), 10_000);
    let first = reserve(&id, "stock-01", 1, 70, until);
    let second = reserve(&id, "stock-02", 1, 70, until);
    let left_id = first.envelope.attempt_id.clone();
    let right_id = second.envelope.attempt_id.clone();
    let (left, right) = tokio::join!(store.reserve(first), other.reserve(second));
    let (left, right) = (left?, right?);
    let winner = match (left, right) {
        (Reserved::Yes, Reserved::Budget) => left_id,
        (Reserved::Budget, Reserved::Yes) => right_id,
        other => panic!("unexpected reservations: {other:?}"),
    };
    let mid = store.snapshot(&id).await?.unwrap();
    assert_eq!(mid.reserved_micros, 70);
    let artifact = artifacts.write(&winner, &json!({"sku":"test"}))?;
    store.complete(finish(&winner, &artifact, 20)).await?;
    other.complete(finish(&winner, &artifact, 20)).await?;
    let done = store.snapshot(&id).await?.unwrap();
    assert_eq!((done.spent_micros, done.reserved_micros), (20, 0));
    let events = store.events(&id, 0, 100).await?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "task_accepted")
            .count(),
        1
    );
    assert!(events.iter().any(|event| event.kind == "budget_soft_cap"));
    Ok(())
}

#[tokio::test]
async fn recovery_charges_ambiguous_lease_and_keeps_accepted_artifact() -> Result<()> {
    let temp = tempdir()?;
    let artifacts = Artifacts::open(temp.path())?;
    let store = Store::open(temp.path())?;
    let mut plan = inventory(2, "default", false)?;
    plan.brief.budget = Budget {
        soft_micros: 100,
        hard_micros: 100,
    };
    let id = store.submit(plan, 8).await?;
    let until = after(now_ms(), 1_000);
    let first = reserve(&id, "stock-01", 1, 30, until);
    let second = reserve(&id, "stock-02", 1, 30, until);
    let first_id = first.envelope.attempt_id.clone();
    let second_id = second.envelope.attempt_id.clone();
    assert_eq!(store.reserve(first).await?, Reserved::Yes);
    assert_eq!(store.reserve(second).await?, Reserved::Yes);
    let committed = artifacts.write(&first_id, &json!({"durable":true}))?;
    store.complete(finish(&first_id, &committed, 10)).await?;
    let orphan = artifacts.write(&second_id, &json!({"durable":false}))?;
    drop(store);

    let reopened = Store::open(temp.path())?;
    reopened.expire(after(until, 1)).await?;
    reopened.complete(finish(&second_id, &orphan, 3)).await?;
    let run = reopened.snapshot(&id).await?.unwrap();
    assert_eq!((run.spent_micros, run.reserved_micros), (40, 0));
    assert_eq!(
        run.tasks["stock-01"].artifact.as_deref(),
        Some(committed.as_str())
    );
    assert_eq!(run.tasks["stock-02"].state, "pending");
    assert_eq!(artifacts.collect(&reopened.artifact_ids().await?)?, 1);
    assert_eq!(artifacts.read(&committed)?, json!({"durable":true}));
    assert!(artifacts.read(&orphan).is_err());
    Ok(())
}

#[tokio::test]
async fn reorg_preserves_accepted_work_and_cancellation_drains_without_committing() -> Result<()> {
    let temp = tempdir()?;
    let store = Store::open(temp.path())?;
    let artifacts = Artifacts::open(temp.path())?;
    let mut plan = inventory(2, "default", false)?;
    plan.brief.budget = Budget {
        soft_micros: 100,
        hard_micros: 100,
    };
    let id = store.submit(plan.clone(), 8).await?;
    let until = after(now_ms(), 10_000);
    let accepted = reserve(&id, "stock-01", 1, 10, until);
    let old = reserve(&id, "stock-02", 1, 30, until);
    let accepted_id = accepted.envelope.attempt_id.clone();
    let old_id = old.envelope.attempt_id.clone();
    assert_eq!(store.reserve(accepted).await?, Reserved::Yes);
    assert_eq!(store.reserve(old).await?, Reserved::Yes);
    let ok = artifacts.write(&accepted_id, &json!({"original":true}))?;
    store.complete(finish(&accepted_id, &ok, 5)).await?;
    let mut invalid = plan.clone();
    invalid.organization.tasks[0]
        .instructions
        .push_str(" change accepted work");
    assert!(store.reorg(&id, 1, invalid, 8).await.is_err());
    plan.organization.tasks[1]
        .instructions
        .push_str(" Use the revised threshold.");
    assert_eq!(store.reorg(&id, 1, plan.clone(), 8).await?, 2);
    assert!(store.reorg(&id, 1, plan, 8).await.is_err());
    assert_eq!(store.snapshot(&id).await?.unwrap().reserved_micros, 30);
    let stale = artifacts.write(&old_id, &json!({"stale":true}))?;
    store.complete(finish(&old_id, &stale, 7)).await?;
    let current = reserve(&id, "stock-02", 2, 20, until);
    let current_id = current.envelope.attempt_id.clone();
    assert_eq!(store.reserve(current).await?, Reserved::Yes);
    assert!(store.cancel(&id).await?);
    assert_eq!(store.snapshot(&id).await?.unwrap().reserved_micros, 20);
    let late = artifacts.write(&current_id, &json!({"late":true}))?;
    store.complete(finish(&current_id, &late, 8)).await?;
    let final_run = store.snapshot(&id).await?.unwrap();
    assert_eq!(final_run.state, "cancelled");
    assert_eq!(final_run.tasks["stock-01"].artifact_revision, Some(1));
    assert!(final_run.tasks["stock-02"].artifact.is_none());
    assert_eq!((final_run.spent_micros, final_run.reserved_micros), (20, 0));
    let events = store.events(&id, 0, 100).await?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "stale_result_ignored")
            .count(),
        2
    );
    let cursor = events[events.len() - 2].seq;
    assert_eq!(
        store.events(&id, cursor, 100).await?[0].seq,
        events.last().unwrap().seq
    );
    assert!(store.archived_plan(&id, 1).await?.is_some());
    Ok(())
}
