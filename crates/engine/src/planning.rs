use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use plugah_domain::{
    Brief, Budget, Contract, Direction, KeyResult, Limits, ModelTurn, Objective, Operation,
    Organization, Plan, Reducer, Role, Task,
};
use serde_json::{Value, json};

pub fn inventory(count: usize, route: &str, review: bool) -> Result<Plan> {
    inventory_plan(count, route, review, false)
}

pub fn inventory_plan(count: usize, route: &str, review: bool, use_tools: bool) -> Result<Plan> {
    ensure!((1..=64).contains(&count), "specialist count must be 1–64");
    let team_count = count.min(4);
    let mut roles = vec![role(
        "lead",
        "Inventory lead",
        None,
        use_tools.then_some("inventory.summary"),
    )];
    let mut tasks = Vec::with_capacity(count + 1);
    let mut objectives = vec![objective(
        "complete-review",
        "lead",
        "Complete the inventory review",
        count + 1,
    )];
    for team in 0..team_count {
        let id = format!("team-{}", team + 1);
        let size = (0..count)
            .filter(|index| index % team_count == team)
            .count();
        objectives.push(objective(&id, &id, "Review assigned stock counts", size));
        roles.push(role(&id, "Inventory team lead", Some("lead"), None));
    }
    let count_schema = json!({"type":"object","required":["sku","expected","observed"],"additionalProperties":false,
        "properties":{"sku":{"type":"string"},"expected":{"type":"integer","minimum":0},"observed":{"type":"integer","minimum":0}}});
    let report_schema = json!({"type":"object","required":["sku","difference","recount"],"additionalProperties":false,
        "properties":{"sku":{"type":"string"},"difference":{"type":"integer"},"recount":{"type":"boolean"}}});
    for index in 1..=count {
        let worker = format!("worker-{index:02}");
        let manager = format!("team-{}", 1 + (index - 1) % team_count);
        roles.push(role(
            &worker,
            "Inventory specialist",
            Some(&manager),
            use_tools.then_some("inventory.inspect"),
        ));
        let sku = format!("SKU-{index:02}");
        let mut output_schema = report_schema.clone();
        output_schema["properties"]["sku"]["const"] = json!(sku);
        tasks.push(Task {id:format!("stock-{index:02}"),owner:worker,instructions:"Check the assigned stock count. Copy the SKU from data.sku. Subtract expected from observed to get difference. For example, when observed is 9 and expected is 12, difference is -3 and recount is true. When the counts match, difference is 0 and recount is false.".into(),
            input:json!({"sku":sku,"expected":20+index,"observed":20+index-index%3}),dependencies:vec![],
            contract:Contract {input_schema:inputs(count_schema.clone(),json!({"type":"object","maxProperties":0})),
                output_schema,
                done:"Return the assigned SKU, signed difference, and whether a recount is needed.".into()},
            operation:operation(route,192,use_tools.then_some("inventory.inspect")),review:review.then(||turn(route,192)),max_attempts:3});
    }
    tasks.push(Task { id:"summary".into(),owner:"lead".into(),instructions:"Read every dependency report. Count the items checked and list the exact SKU for each report where recount is true.".into(),
        input:Value::Null,dependencies:tasks.iter().map(|task|task.id.clone()).collect(),
        contract:Contract {input_schema:inputs(json!({"type":"null"}),json!({"type":"object","minProperties":count,"maxProperties":count,"additionalProperties":report_schema})),
            output_schema:json!({"type":"object","required":["checked","recount_skus"],"additionalProperties":false,
                "properties":{"checked":{"const":count},"recount_skus":{"type":"array","uniqueItems":true,"items":{"type":"string"}}}}),
            done:"Include the checked item count and every SKU flagged for a recount.".into()},
        operation:operation(route,512,use_tools.then_some("inventory.summary")), review:None,max_attempts:3});
    Ok(Plan {
        brief: Brief {
            title: "Inventory reconciliation".into(),
            goal: "Review stock counts and identify discrepancies".into(),
            deliverables: vec!["Inventory discrepancy report".into()],
            success_criteria: vec![format!("Check all {count} SKUs")],
            constraints: vec!["Read-only analysis".into()],
            answers: Default::default(),
            budget: Budget {
                soft_micros: 0,
                hard_micros: 0,
            },
        },
        limits: Limits {
            max_active: count.min(64),
            ..Limits::default()
        },
        organization: Organization {
            roles,
            tasks,
            objectives,
        },
    })
}

fn role(id: &str, title: &str, manager: Option<&str>, capability: Option<&str>) -> Role {
    Role {
        id: id.into(),
        title: title.into(),
        manager: manager.map(str::to_owned),
        capabilities: capability
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
    }
}

fn objective(id: &str, owner: &str, description: &str, count: usize) -> Objective {
    Objective {
        id: id.into(),
        owner: owner.into(),
        description: description.into(),
        key_results: vec![KeyResult {
            id: "accepted".into(),
            reducer: Reducer::Count,
            pointer: None,
            target: count as f64,
            direction: Direction::AtLeast,
        }],
    }
}

fn turn(route: &str, max_output_tokens: u32) -> ModelTurn {
    ModelTurn {
        route: route.into(),
        fallback: None,
        max_output_tokens,
    }
}

fn operation(route: &str, tokens: u32, tool: Option<&str>) -> Operation {
    match tool {
        Some(name) => Operation::Tool { name: name.into() },
        None => Operation::Model(turn(route, tokens)),
    }
}

fn inputs(data: Value, deps: Value) -> Value {
    json!({"type":"object","required":["data","dependencies"],"additionalProperties":false,
        "properties":{"data":data,"dependencies":deps}})
}

#[derive(Clone, Copy)]
pub enum Stage {
    Discovery,
    Planning,
}

pub fn proposal_run(
    brief: &Brief,
    budget: Budget,
    route: &str,
    allowed_routes: Vec<String>,
    stage: Stage,
    max_output_tokens: u32,
    specialists: usize,
) -> Result<Plan> {
    brief.validate()?;
    budget.validate()?;
    let (stage, instructions, schema) = match stage {
        Stage::Discovery => ("discovery", "Read the brief and its existing answers. Ask up to five specific questions about unresolved decisions that would change the work or its acceptance criteria. Return an empty questions array if the brief is sufficient.".to_owned(),
            json!({"type":"object","required":["questions"],"additionalProperties":false,"properties":{"questions":{"type":"array","maxItems":5,"items":{"type":"string","minLength":1,"maxLength":512}}}})),
        Stage::Planning => ("planning", format!("Create a project-specific Organization for the brief. Match the example's JSON shape, with roles, tasks, and objectives. Supply exactly one root role and use IDs made of letters, digits, hyphens, or underscores. Use the allowed routes and build a task dependency DAG, with no unresolved references. Use explicit JSON Schemas for each task's data/dependencies input and result. A manager can optionally review its direct report's work. All tasks have an owner. Prefer at most {specialists} specialist roles. Work must stay within the brief. Use model operations. Here is a miniature shape example: {}",
            serde_json::to_string(&inventory(1,route,false)?.organization)?),
            json!({"type":"object","required":["roles","tasks"],"additionalProperties":false,
                "properties":{"roles":{"type":"array","minItems":1},"tasks":{"type":"array","minItems":1},"objectives":{"type":"array"}}})),
    };
    let mut planning_brief = brief.clone();
    planning_brief.title = format!("{} / {stage}", brief.title);
    planning_brief.budget = budget;
    Ok(Plan {brief:planning_brief,limits:Limits {max_active:1,..Limits::default()},organization:Organization {
        roles:vec![role("planner","Organization planner",None,None)],objectives:vec![],tasks:vec![Task {
            id:"proposal".into(),owner:"planner".into(),instructions,
            input:json!({"stage":stage,"brief":brief,"allowed_routes":allowed_routes,"default_route":route,"specialists":specialists}),
            dependencies:vec![],contract:Contract {input_schema:inputs(json!({"type":"object"}),json!({"type":"object"})),
                output_schema:schema,done:"Return a structured proposal that the operator can review before applying it.".into()},
            operation:Operation::Model(turn(route,max_output_tokens)),review:None,max_attempts:2,
        }],
    }})
}
