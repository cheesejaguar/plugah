use anyhow::{Context, Result};
use plugah_domain::{ModelTurn, Operation, Plan};
use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Serialize)]
pub struct Forecast {
    pub model_tasks: usize,
    pub reviewed_tasks: usize,
    pub max_model_attempts: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub upper_micros: Option<i64>,
    pub hard_micros: i64,
}

pub fn estimate(config: &Config, plan: &Plan) -> Result<Forecast> {
    let mut result = Forecast {
        model_tasks: 0,
        reviewed_tasks: 0,
        max_model_attempts: 0,
        max_input_tokens: 0,
        max_output_tokens: 0,
        upper_micros: Some(0),
        hard_micros: plan.brief.budget.hard_micros,
    };
    for task in &plan.organization.tasks {
        let attempts = u64::from(task.max_attempts);
        if let Operation::Model(turn) = &task.operation {
            result.model_tasks += 1;
            add(config, &mut result, turn, attempts)?;
        }
        if let Some(review) = &task.review {
            result.reviewed_tasks += 1;
            add(config, &mut result, review, attempts * attempts)?;
        }
    }
    Ok(result)
}

fn add(config: &Config, result: &mut Forecast, turn: &ModelTurn, attempts: u64) -> Result<()> {
    let output = u64::from(turn.max_output_tokens);
    let mut max_input = 0;
    let mut max_cost = None::<i64>;
    for name in std::iter::once(&turn.route).chain(turn.fallback.as_ref()) {
        let route = config
            .routes
            .get(name)
            .with_context(|| format!("unknown route {name}"))?;
        let Some(input) = u64::from(route.max_context_tokens).checked_sub(output) else {
            continue;
        };
        if input < u64::from(route.input_overhead_tokens) {
            continue;
        }
        max_input = max_input.max(input);
        max_cost = Some(max_cost.unwrap_or(0).max(route.cost(input, output)?));
    }
    let max_cost = max_cost.context("no route can fit the declared output and input overhead")?;
    result.max_model_attempts += attempts;
    result.max_input_tokens += attempts * max_input;
    result.max_output_tokens += attempts * output;
    result.upper_micros = result
        .upper_micros
        .and_then(|total| total.checked_add(max_cost.checked_mul(attempts as i64)?));
    Ok(())
}
