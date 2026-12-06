use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use super::{Dispatch, Finished, Outcome, Phase, Reserved, Store, event, finalize, now_ms};

impl Store {
    pub(crate) async fn reserve(&self, dispatch: Dispatch) -> Result<Reserved> {
        self.call(move |db| {
            ensure!(dispatch.reserve_micros >= 0, "negative reservation");
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let env = &dispatch.envelope;
            let run = &env.run_id;
            let now = now_ms();
            let budget = tx.query_row("SELECT spent_micros,reserved_micros,soft_micros,hard_micros FROM runs
                WHERE id=?1 AND revision=?2 AND state='active' AND deadline_ms>?3",
                params![run,env.revision,now], |r| Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?,r.get::<_, i64>(2)?,r.get::<_, i64>(3)?))).optional()?;
            let Some((spent,reserved,soft,hard)) = budget else { return Ok(Reserved::Changed) };
            let Some(projected) = spent.checked_add(reserved).and_then(|sum| sum.checked_add(dispatch.reserve_micros)) else {
                return Ok(Reserved::Budget);
            };
            if projected > hard { return Ok(Reserved::Budget); }
            let (global, backend, turns): (u32,u32,u32) = tx.query_row("SELECT count(*),
                count(CASE WHEN backend=?1 THEN 1 END),count(CASE WHEN run_id=?2 THEN 1 END)
                FROM attempts WHERE status='active'", params![dispatch.backend,run], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            if global as usize >= dispatch.global_limit || backend as usize >= dispatch.backend_limit || turns as usize >= dispatch.run_limit {
                return Ok(Reserved::Capacity);
            }
            let (work, reviews) = match dispatch.phase { Phase::Work => (1,0), Phase::Review => (0,1) };
            let changed = tx.execute("UPDATE tasks SET state=?4,attempt_id=?5,work_attempts=work_attempts+?6,
                review_attempts=review_attempts+?7,updated_ms=?8 WHERE run_id=?1 AND id=?2 AND state=?3 AND ready_ms<=?8",
                params![run,env.task_id,dispatch.phase.ready(),dispatch.phase.active(),env.attempt_id,work,reviews,now])?;
            if changed == 0 { return Ok(Reserved::Changed); }
            tx.execute("INSERT INTO attempts (id,run_id,task_id,revision,phase,status,backend,route,reserve_micros,expires_ms)
                VALUES (?1,?2,?3,?4,?5,'active',?6,?7,?8,?9)", params![env.attempt_id,run,env.task_id,env.revision,
                dispatch.phase.name(),dispatch.backend,dispatch.route,dispatch.reserve_micros,dispatch.expires_ms])?;
            tx.execute("UPDATE runs SET reserved_micros=reserved_micros+?2 WHERE id=?1", params![run,dispatch.reserve_micros])?;
            if spent.saturating_add(reserved) <= soft && projected > soft {
                event(&tx,run,env.revision,"budget_soft_cap",json!({"soft_micros":soft,"projected_micros":projected}))?;
            }
            event(&tx,run,env.revision,"dispatched",json!({"message":env,"route":dispatch.route,"backend":dispatch.backend,
                "reserve_micros":dispatch.reserve_micros,"queue_ms":now.saturating_sub(dispatch.ready_ms).max(0)}))?;
            tx.commit()?;
            Ok(Reserved::Yes)
        }).await
    }

    pub(crate) async fn complete(&self, finished: Finished) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            settle(&tx, finished, false)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn expire(&self, now: i64) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let expired = {
                let mut stmt = tx.prepare_cached("SELECT id,reserve_micros FROM attempts WHERE status='active' AND expires_ms<=?1")?;
                stmt.query_map([now], |r| Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (attempt_id, reserve) in expired {
                settle(&tx, Finished {attempt_id,actual_micros:reserve,estimated:true,
                    outcome:Outcome::Failed {reason:"attempt lease expired".into(),retry_at_ms:Some(now)},duration_ms:0,tokens:None},true)?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub(crate) async fn block(
        &self,
        run: &str,
        revision: u32,
        task: &str,
        reason: String,
    ) -> Result<bool> {
        let (run, task) = (run.to_owned(), task.to_owned());
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute("UPDATE tasks SET state='blocked',feedback=?4,updated_ms=?5 WHERE run_id=?1 AND id=?3
                AND state IN ('pending','review') AND EXISTS(SELECT 1 FROM runs WHERE id=?1 AND revision=?2 AND state='active')",
                params![run,revision,task,reason,now_ms()])?;
            if changed != 0 {
                event(&tx,&run,revision,"task_blocked",json!({"task_id":task,"reason":reason}))?;
                finalize(&tx,&run,revision)?;
            }
            tx.commit()?;
            Ok(changed != 0)
        }).await
    }
}

fn settle(tx: &Transaction<'_>, mut done: Finished, expired: bool) -> Result<()> {
    let id = &done.attempt_id;
    let attempt = tx.query_row("SELECT run_id,task_id,revision,phase,reserve_micros,expires_ms FROM attempts WHERE id=?1 AND status='active'",
        [id], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?,r.get::<_, u32>(2)?,r.get::<_, String>(3)?,r.get::<_, i64>(4)?,r.get::<_, i64>(5)?))).optional()?;
    let Some((run, task, revision, phase, reserve, expires_ms)) = attempt else {
        return Ok(());
    };
    let now = now_ms();
    let expired = expired || now >= expires_ms;
    if expired {
        done.outcome = Outcome::Failed {
            reason: "attempt lease expired".into(),
            retry_at_ms: Some(now),
        };
    }
    let phase = if phase == "work" {
        Phase::Work
    } else {
        Phase::Review
    };
    ensure!(done.actual_micros >= 0, "negative settlement");
    let (current_revision, state, deadline, spent): (u32, String, i64, i64) = tx.query_row(
        "SELECT revision,state,deadline_ms,spent_micros
        FROM runs WHERE id=?1",
        [&run],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let new_spent = spent.saturating_add(done.actual_micros);
    tx.execute(
        "UPDATE runs SET reserved_micros=reserved_micros-?2,spent_micros=?3 WHERE id=?1",
        params![run, reserve, new_spent],
    )?;
    let status = if expired { "expired" } else { "finished" };
    tx.execute(
        "UPDATE attempts SET status=?2,actual_micros=?3 WHERE id=?1",
        params![id, status, done.actual_micros],
    )?;
    event(
        tx,
        &run,
        revision,
        "attempt_settled",
        json!({"task_id":task,"attempt_id":id,"reserved_micros":reserve,
        "actual_micros":done.actual_micros,"estimated":done.estimated,"expired":expired,"duration_ms":done.duration_ms,
        "input_tokens":done.tokens.map(|tokens| tokens.0),"output_tokens":done.tokens.map(|tokens| tokens.1)}),
    )?;
    if done.actual_micros > reserve {
        tx.execute(
            "UPDATE runs SET state='failed' WHERE id=?1 AND state IN ('active','succeeded')",
            [&run],
        )?;
        tx.execute("UPDATE tasks SET state='failed',feedback='provider exceeded reservation',attempt_id=NULL,updated_ms=?2
            WHERE run_id=?1 AND state IN ('pending','working','review','reviewing')", params![run,now])?;
        return event(
            tx,
            &run,
            current_revision,
            "budget_bound_exceeded",
            json!({"task_id":task,"attempt_id":id,"spent_micros":new_spent}),
        );
    }
    let attempts: Option<(u32, u32)> = tx
        .query_row(
            "SELECT work_attempts,review_attempts FROM tasks WHERE run_id=?1 AND id=?2
        AND attempt_id=?3 AND state=?4",
            params![run, task, id, phase.active()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if revision != current_revision || state != "active" || attempts.is_none() {
        return event(
            tx,
            &run,
            revision,
            "stale_result_ignored",
            json!({"task_id":task,"attempt_id":id}),
        );
    }
    let (work_attempts, review_attempts) = attempts.context("attempt no longer current")?;
    if now >= deadline {
        transition(tx, &run, &task, "failed", now, Some("run deadline reached"))?;
        event(
            tx,
            &run,
            revision,
            "task_failed",
            json!({"task_id":task,"reason":"run deadline reached"}),
        )?;
        return finalize(tx, &run, revision);
    }

    match done.outcome {
        Outcome::Accepted { artifact, report } => {
            tx.execute(
                "UPDATE attempts SET artifact=COALESCE(artifact,?2) WHERE id=?1",
                params![id, artifact],
            )?;
            tx.execute("UPDATE tasks SET state='accepted',artifact=?3,artifact_revision=?4,draft=NULL,attempt_id=NULL,feedback=NULL,updated_ms=?5
                WHERE run_id=?1 AND id=?2",params![run,task,artifact,revision,now])?;
            event(
                tx,
                &run,
                revision,
                "task_accepted",
                json!({"task_id":task,"attempt_id":id,"artifact":artifact,"report":report}),
            )?;
        }
        Outcome::Draft { artifact, report } => {
            tx.execute(
                "UPDATE attempts SET artifact=?2 WHERE id=?1",
                params![id, artifact],
            )?;
            tx.execute("UPDATE tasks SET state='review',draft=?3,attempt_id=NULL,review_attempts=0,ready_ms=?4,updated_ms=?4
                WHERE run_id=?1 AND id=?2",params![run,task,artifact,now])?;
            event(
                tx,
                &run,
                revision,
                "report_submitted",
                json!({"message":report,"artifact":artifact}),
            )?;
        }
        Outcome::Rejected { feedback } => {
            let max_attempts = task_attempt_limit(tx, &run, revision, &task)?;
            let next = if work_attempts < max_attempts {
                "pending"
            } else {
                "failed"
            };
            transition(tx, &run, &task, next, now, Some(&feedback))?;
            event(
                tx,
                &run,
                revision,
                "review_rejected",
                json!({"task_id":task,"attempt_id":id,"feedback":feedback,"state":next}),
            )?;
        }
        Outcome::Failed {
            reason,
            retry_at_ms,
        } => {
            let n = if phase == Phase::Work {
                work_attempts
            } else {
                review_attempts
            };
            let max_attempts = task_attempt_limit(tx, &run, revision, &task)?;
            let retry = retry_at_ms.filter(|at| *at < deadline && n < max_attempts);
            let (next, ready, kind) = match retry {
                Some(at) => (phase.ready(), at, "retry_scheduled"),
                None => ("failed", now, "task_failed"),
            };
            let feedback = if phase == Phase::Review && next == phase.ready() {
                None
            } else {
                Some(reason.as_str())
            };
            transition(tx, &run, &task, next, ready, feedback)?;
            event(
                tx,
                &run,
                revision,
                kind,
                json!({"task_id":task,"attempt_id":id,"reason":reason,"ready_ms":ready}),
            )?;
        }
    }
    finalize(tx, &run, revision)
}

fn transition(
    tx: &Transaction<'_>,
    run: &str,
    task: &str,
    state: &str,
    ready: i64,
    feedback: Option<&str>,
) -> Result<()> {
    tx.execute("UPDATE tasks SET state=?3,attempt_id=NULL,ready_ms=?4,updated_ms=?5,
        feedback=COALESCE(?6,feedback),draft=CASE WHEN ?3='review' THEN draft ELSE NULL END WHERE run_id=?1 AND id=?2",
        params![run,task,state,ready,now_ms(),feedback])?;
    Ok(())
}

fn task_attempt_limit(tx: &Transaction<'_>, run: &str, revision: u32, task: &str) -> Result<u32> {
    let document: String = tx.query_row(
        "SELECT document FROM plans WHERE run_id=?1 AND revision=?2",
        params![run, revision],
        |r| r.get(0),
    )?;
    let plan: plugah_domain::Plan = serde_json::from_str(&document)?;
    Ok(plan
        .organization
        .task(task)
        .context("attempt task is missing from its plan")?
        .max_attempts)
}
