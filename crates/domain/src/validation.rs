use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::{
    Address, Brief, Budget, Envelope, Limits, MAX_ACTIVE, MAX_DOCUMENT_BYTES, MAX_ROLES, MAX_TASKS,
    MessageKind, ModelTurn, Operation, Organization, Plan, Reducer, Role, Task,
};

pub fn check_schema(schema: &Value) -> Result<()> {
    let mut values = vec![schema];
    while let Some(value) = values.pop() {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if matches!(key.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef") {
                        ensure!(
                            value
                                .as_str()
                                .is_some_and(|reference| reference.starts_with('#')),
                            "JSON Schema references must be local fragments"
                        );
                    }
                    values.push(value);
                }
            }
            Value::Array(items) => values.extend(items),
            _ => {}
        }
    }
    jsonschema::validator_for(schema)
        .map_err(|error| anyhow::anyhow!("invalid JSON Schema: {error}"))?;
    Ok(())
}

pub fn validate_value(schema: &Value, value: &Value) -> Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| anyhow::anyhow!("invalid JSON Schema: {error}"))?;
    validator.validate(value).map_err(|error| {
        anyhow::anyhow!(
            "JSON Schema validation failed at {} ({})",
            error.instance_path(),
            error.schema_path()
        )
    })
}

fn identifier(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid identifier {id:?}"
    );
    Ok(())
}

fn nonempty(text: &str, field: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "{field} is empty");
    Ok(())
}

impl Budget {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (0..=self.hard_micros).contains(&self.soft_micros),
            "budget must satisfy 0 <= soft_micros <= hard_micros"
        );
        Ok(())
    }
}

impl Brief {
    pub fn validate(&self) -> Result<()> {
        nonempty(&self.title, "brief title")?;
        nonempty(&self.goal, "brief goal")?;
        ensure!(
            !self.deliverables.is_empty(),
            "brief needs at least one deliverable"
        );
        ensure!(
            !self.success_criteria.is_empty(),
            "brief needs at least one success criterion"
        );
        for item in self.deliverables.iter().chain(&self.success_criteria) {
            nonempty(item, "deliverable and success criterion")?;
        }
        self.budget.validate()
    }
}

impl Limits {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (1..=MAX_ACTIVE).contains(&self.max_active),
            "max_active must be 1–{MAX_ACTIVE}"
        );
        ensure!(
            (1..=7 * 86_400).contains(&self.deadline_secs),
            "deadline_secs must be 1–604800"
        );
        Ok(())
    }
}

impl ModelTurn {
    pub fn validate(&self) -> Result<()> {
        identifier(&self.route)?;
        if let Some(fallback) = &self.fallback {
            identifier(fallback)?;
            ensure!(
                fallback != &self.route,
                "fallback must differ from primary route"
            );
        }
        ensure!(
            (1..=65_536).contains(&self.max_output_tokens),
            "invalid output token limit"
        );
        Ok(())
    }
}

impl Plan {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_DOCUMENT_BYTES,
            "plan exceeds size limit"
        );
        self.brief.validate()?;
        self.limits.validate()?;
        self.organization.validate()
    }
}

impl Organization {
    pub fn role(&self, id: &str) -> Option<&Role> {
        self.roles.iter().find(|role| role.id == id)
    }

    pub fn task(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == id)
    }

    pub fn supervisor(&self, task: &Task) -> Option<&str> {
        self.role(&task.owner)?.manager.as_deref()
    }

    pub fn manages(&self, supervisor: &str, role: &str) -> bool {
        let mut current = Some(role);
        for _ in 0..self.roles.len() {
            let Some(id) = current else { return false };
            if id == supervisor {
                return true;
            }
            current = self.role(id).and_then(|role| role.manager.as_deref());
        }
        false
    }

    /// Returns the first role below the root for fair dispatch across branches.
    pub fn team(&self, role: &str) -> String {
        let mut team = role;
        let mut manager = self.role(role).and_then(|role| role.manager.as_deref());
        while let Some(id) = manager {
            manager = self.role(id).and_then(|role| role.manager.as_deref());
            if manager.is_some() {
                team = id;
            }
        }
        team.to_owned()
    }

    pub fn authorize(&self, task: &Task, envelope: &Envelope) -> Result<()> {
        ensure!(
            envelope.task_id == task.id,
            "message does not match its task"
        );
        let owner = Address::Role(task.owner.clone());
        let supervisor = self
            .supervisor(task)
            .map(|id| Address::Role(id.to_owned()))
            .unwrap_or(Address::Coordinator);
        let (sender, recipient) = match envelope.kind {
            MessageKind::Assignment => (supervisor, owner),
            MessageKind::Report => (owner, supervisor),
            MessageKind::Review => (Address::Coordinator, supervisor),
        };
        ensure!(
            envelope.sender == sender && envelope.recipient == recipient,
            "message violates reporting authority"
        );
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_ROLES).contains(&self.roles.len()),
            "organization must have 1–{MAX_ROLES} roles"
        );
        ensure!(
            (1..=MAX_TASKS).contains(&self.tasks.len()),
            "plan must have 1–{MAX_TASKS} tasks"
        );
        let roles: BTreeMap<_, _> = self
            .roles
            .iter()
            .map(|role| (role.id.as_str(), role))
            .collect();
        ensure!(roles.len() == self.roles.len(), "duplicate role ID");
        ensure!(
            self.roles
                .iter()
                .filter(|role| role.manager.is_none())
                .count()
                == 1,
            "organization needs exactly one root role"
        );
        for role in &self.roles {
            identifier(&role.id)?;
            nonempty(&role.title, "role title")?;
            let mut visited = BTreeSet::from([role.id.as_str()]);
            let mut manager = role.manager.as_deref();
            while let Some(id) = manager {
                ensure!(visited.insert(id), "reporting cycle at {id}");
                manager = roles
                    .get(id)
                    .with_context(|| format!("unknown manager {id}"))?
                    .manager
                    .as_deref();
            }
        }

        let task_ids: BTreeSet<_> = self.tasks.iter().map(|task| task.id.as_str()).collect();
        ensure!(task_ids.len() == self.tasks.len(), "duplicate task ID");
        let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut incoming = BTreeMap::new();
        for task in &self.tasks {
            identifier(&task.id)?;
            nonempty(&task.instructions, "task instructions")?;
            nonempty(&task.contract.done, "definition of done")?;
            ensure!(
                (1..=8).contains(&task.max_attempts),
                "max_attempts must be 1–8 for {}",
                task.id
            );
            let role = roles
                .get(task.owner.as_str())
                .with_context(|| format!("unknown owner {}", task.owner))?;
            match &task.operation {
                Operation::Model(turn) => turn.validate()?,
                Operation::Tool { name } => ensure!(
                    role.capabilities.contains(name),
                    "role {} lacks capability {name}",
                    role.id
                ),
            }
            if let Some(review) = &task.review {
                ensure!(
                    role.manager.is_some(),
                    "review for {} requires a manager",
                    task.id
                );
                review.validate()?;
            }
            check_schema(&task.contract.input_schema)
                .with_context(|| format!("input schema for {}", task.id))?;
            check_schema(&task.contract.output_schema)
                .with_context(|| format!("output schema for {}", task.id))?;
            if task.dependencies.is_empty() {
                validate_value(
                    &task.contract.input_schema,
                    &serde_json::json!({"data": task.input, "dependencies": {}}),
                )
                .with_context(|| format!("static input for {}", task.id))?;
            }
            let mut unique = BTreeSet::new();
            for dependency in &task.dependencies {
                let id = dependency.as_str();
                ensure!(
                    task_ids.contains(id),
                    "unknown dependency {id} for {}",
                    task.id
                );
                ensure!(
                    unique.insert(id),
                    "duplicate dependency {id} for {}",
                    task.id
                );
                successors.entry(id).or_default().push(&task.id);
            }
            incoming.insert(task.id.as_str(), task.dependencies.len());
        }
        let mut ready: VecDeque<_> = incoming
            .iter()
            .filter_map(|(&id, &count)| (count == 0).then_some(id))
            .collect();
        let mut visited = 0;
        while let Some(id) = ready.pop_front() {
            visited += 1;
            for &next in successors.get(id).into_iter().flatten() {
                let count = incoming
                    .get_mut(next)
                    .context("missing dependency counter")?;
                *count -= 1;
                if *count == 0 {
                    ready.push_back(next);
                }
            }
        }
        ensure!(visited == self.tasks.len(), "task dependency cycle");

        let mut objective_ids = BTreeSet::new();
        for objective in &self.objectives {
            identifier(&objective.id)?;
            ensure!(
                objective_ids.insert(&objective.id),
                "duplicate objective {}",
                objective.id
            );
            ensure!(
                roles.contains_key(objective.owner.as_str()),
                "unknown objective owner {}",
                objective.owner
            );
            nonempty(&objective.description, "objective description")?;
            ensure!(
                !objective.key_results.is_empty(),
                "objective {} needs key results",
                objective.id
            );
            let mut keys = BTreeSet::new();
            for key in &objective.key_results {
                identifier(&key.id)?;
                ensure!(keys.insert(&key.id), "duplicate key result {}", key.id);
                ensure!(key.target.is_finite(), "key result target must be finite");
                match (key.reducer, &key.pointer) {
                    (Reducer::Count, None) => {}
                    (Reducer::Sum | Reducer::Mean, Some(pointer))
                        if pointer.is_empty() || pointer.starts_with('/') => {}
                    _ => bail!(
                        "key result {} has an invalid JSON pointer for its reducer",
                        key.id
                    ),
                }
            }
        }
        Ok(())
    }
}
