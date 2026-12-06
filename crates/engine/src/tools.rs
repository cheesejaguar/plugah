use anyhow::{Context, Result, bail, ensure};
use plugah_domain::Role;
use serde_json::{Value, json};

pub const TOOL_NAMES: &[&str] = &["inventory.inspect", "inventory.summary"];

pub fn run(name: &str, role: &Role, input: &Value) -> Result<Value> {
    ensure!(
        role.capabilities.contains(name),
        "role {} lacks capability {name}",
        role.id
    );
    match name {
        "inventory.inspect" => inspect(&input["data"]),
        "inventory.summary" => summarize(&input["dependencies"]),
        _ => bail!("unknown tool {name}"),
    }
}

pub(crate) fn inspect(data: &Value) -> Result<Value> {
    let expected = data["expected"]
        .as_i64()
        .context("missing expected count")?;
    let observed = data["observed"]
        .as_i64()
        .context("missing observed count")?;
    let sku = data["sku"].as_str().context("missing SKU")?;
    let difference = observed
        .checked_sub(expected)
        .context("count difference overflow")?;
    Ok(json!({"sku": sku, "difference": difference, "recount": difference != 0}))
}

pub(crate) fn summarize(dependencies: &Value) -> Result<Value> {
    let reports = dependencies.as_object().context("missing reports")?;
    let mut skus = Vec::new();
    for report in reports.values() {
        if report["recount"]
            .as_bool()
            .context("missing recount flag")?
        {
            skus.push(report["sku"].as_str().context("missing SKU in report")?);
        }
    }
    Ok(json!({"checked": reports.len(), "recount_skus": skus}))
}
