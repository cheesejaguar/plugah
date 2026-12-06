use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use plugah_domain::{Operation, ReviewDecision, validate_value};
use serde_json::Value;

use super::schedule::Work;
use crate::{
    artifacts::Artifacts,
    config::Route,
    provider::{Completion, Failure, Providers, Usage},
    store::{Finished, Outcome, Phase, after, now_ms},
    tools,
};

pub(super) async fn perform(
    work: Work,
    providers: Arc<Providers>,
    artifacts: Artifacts,
) -> Finished {
    let started = Instant::now();
    let id = work.envelope.attempt_id.clone();
    let response = match (&work.route, &work.request, &work.task.operation) {
        (Some(route), Some(request), _) => providers.complete(route, request, work.timeout).await,
        (None, None, Operation::Tool { name }) => Completion {
            result: tools::run(name, &work.role, &work.input)
                .map_err(|error| Failure::new(error.to_string(), false)),
            usage: Usage::Uncharged,
        },
        _ => Completion {
            result: Err(Failure::new("invalid turn dispatch", false)),
            usage: Usage::Uncharged,
        },
    };
    let (actual_micros, estimated, tokens) =
        accounting(work.route.as_ref(), work.reserve, response.usage);
    let outcome = match response.result {
        Ok(value) => {
            let output = tokio::task::spawn_blocking(move || accept(work, artifacts, value)).await;
            match output {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => Outcome::Failed {
                    reason: error.to_string(),
                    retry_at_ms: Some(now_ms()),
                },
                Err(_) => Outcome::Failed {
                    reason: "artifact validation worker stopped".into(),
                    retry_at_ms: Some(now_ms()),
                },
            }
        }
        Err(error) => {
            let delay = error.retry_after.max(Duration::from_millis(
                100 * (1u64 << work.number.saturating_sub(1).min(7)),
            ));
            Outcome::Failed {
                reason: error.message,
                retry_at_ms: error
                    .retry
                    .then(|| after(now_ms(), delay.as_millis().try_into().unwrap_or(u64::MAX))),
            }
        }
    };
    Finished {
        attempt_id: id,
        actual_micros,
        estimated,
        outcome,
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        tokens,
    }
}

fn accept(work: Work, artifacts: Artifacts, output: Value) -> Result<Outcome> {
    if work.phase == Phase::Review {
        let decision: ReviewDecision =
            serde_json::from_value(output).context("review decision violates its contract")?;
        ensure!(
            decision.feedback.len() <= 4_096,
            "review feedback exceeds size limit"
        );
        return Ok(if decision.accepted {
            Outcome::Accepted {
                artifact: work.draft.context("review draft missing")?,
                report: None,
            }
        } else {
            Outcome::Rejected {
                feedback: decision.feedback,
            }
        });
    }
    validate_value(&work.task.contract.output_schema, &output)
        .context("worker output violates its contract")?;
    let artifact = artifacts.write(&work.envelope.attempt_id, &output)?;
    if work.task.review.is_some() {
        Ok(Outcome::Draft {
            artifact,
            report: work.report.context("report envelope missing")?,
        })
    } else {
        Ok(Outcome::Accepted {
            artifact,
            report: work.report,
        })
    }
}

fn accounting(
    route: Option<&Route>,
    reserve: i64,
    usage: Usage,
) -> (i64, bool, Option<(u64, u64)>) {
    match usage {
        Usage::Known { input, output } => (
            route
                .and_then(|route| route.cost(input, output).ok())
                .unwrap_or(i64::MAX),
            false,
            Some((input, output)),
        ),
        Usage::Uncharged => (0, false, None),
        Usage::Unknown => (reserve, true, None),
    }
}
