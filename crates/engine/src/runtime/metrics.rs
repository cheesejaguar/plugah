use std::collections::BTreeMap;

use anyhow::Result;
use plugah_domain::{Direction, Reducer};
use serde::Serialize;

use crate::{artifacts::Artifacts, store::Snapshot};

#[derive(Debug, Serialize)]
pub struct Progress {
    pub teams: BTreeMap<String, BTreeMap<String, usize>>,
    pub key_results: Vec<Metric>,
}

#[derive(Debug, Serialize)]
pub struct Metric {
    pub objective: String,
    pub key_result: String,
    pub owner: String,
    pub value: Option<f64>,
    pub target: f64,
    pub met: bool,
}

pub fn evaluate(run: &Snapshot, artifacts: &Artifacts) -> Result<Progress> {
    let organization = &run.plan.organization;
    let mut teams = BTreeMap::<_, BTreeMap<_, usize>>::new();
    let mut accepted = Vec::new();
    for task in &organization.tasks {
        let record = &run.tasks[&task.id];
        let mut current = organization.role(&task.owner);
        while let Some(role) = current {
            *teams
                .entry(role.id.clone())
                .or_default()
                .entry(record.state.clone())
                .or_default() += 1;
            current = role.manager.as_deref().and_then(|id| organization.role(id));
        }
        if let Some(id) = &record.artifact {
            accepted.push((&task.owner, artifacts.read(id)?));
        }
    }
    let mut key_results = Vec::new();
    for objective in &organization.objectives {
        for key in &objective.key_results {
            let members = accepted
                .iter()
                .filter(|(role, _)| organization.manages(&objective.owner, role));
            let value = match key.reducer {
                Reducer::Count => Some(members.count() as f64),
                Reducer::Sum | Reducer::Mean => {
                    let values = members.filter_map(|(_, output)| {
                        output.pointer(key.pointer.as_deref()?)?.as_f64()
                    });
                    let (sum, count) =
                        values.fold((0.0, 0), |(sum, count), number| (sum + number, count + 1));
                    match key.reducer {
                        Reducer::Sum => Some(sum),
                        Reducer::Mean if count > 0 => Some(sum / f64::from(count)),
                        _ => None,
                    }
                }
            }
            .filter(|value| value.is_finite());
            let met = value.is_some_and(|value| match key.direction {
                Direction::AtLeast => value >= key.target,
                Direction::AtMost => value <= key.target,
            });
            key_results.push(Metric {
                objective: objective.id.clone(),
                key_result: key.id.clone(),
                owner: objective.owner.clone(),
                value,
                target: key.target,
                met,
            });
        }
    }
    Ok(Progress { teams, key_results })
}
