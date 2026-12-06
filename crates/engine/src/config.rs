use std::{collections::BTreeMap, env};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub max_active: usize,
    pub max_runs: usize,
    pub backends: BTreeMap<String, Backend>,
    pub routes: BTreeMap<String, Route>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    pub slots: usize,
    pub timeout_ms: u64,
    pub provider: ProviderKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderKind {
    Fixture {
        #[serde(default)]
        latency_ms: u64,
    },
    Bifrost {
        chat_url: String,
        #[serde(default)]
        key_env: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub backend: String,
    pub model: String,
    pub max_context_tokens: u32,
    pub input_overhead_tokens: u32,
    /// Prices are USD microdollars per one million billable tokens.
    pub input_price: u64,
    pub output_price: u64,
    #[serde(default)]
    pub json_mode: bool,
    #[serde(default)]
    pub json_schema_mode: bool,
    #[serde(default)]
    pub output_field: OutputField,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

impl Config {
    pub fn fixture(slots: usize) -> Self {
        Self {
            max_active: 64,
            max_runs: 32,
            backends: BTreeMap::from([(
                "local".into(),
                Backend {
                    slots,
                    timeout_ms: 10_000,
                    provider: ProviderKind::Fixture { latency_ms: 15 },
                },
            )]),
            routes: BTreeMap::from([(
                "default".into(),
                Route {
                    backend: "local".into(),
                    model: "inventory-fixture".into(),
                    max_context_tokens: 131_072,
                    input_overhead_tokens: 256,
                    input_price: 0,
                    output_price: 0,
                    json_mode: false,
                    json_schema_mode: false,
                    output_field: OutputField::default(),
                },
            )]),
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.max_active),
            "global max_active must be 1–64"
        );
        ensure!((1..=128).contains(&self.max_runs), "max_runs must be 1–128");
        ensure!(
            !self.routes.is_empty(),
            "at least one model route is required"
        );
        for (name, backend) in &self.backends {
            ensure!(
                (1..=64).contains(&backend.slots),
                "backend {name} slots must be 1–64"
            );
            ensure!(
                (100..=600_000).contains(&backend.timeout_ms),
                "backend {name} timeout_ms must be 100–600000"
            );
            match &backend.provider {
                ProviderKind::Bifrost { chat_url, key_env } => {
                    parse_url(chat_url)?;
                    if let Some(key_env) = key_env {
                        ensure!(
                            !key_env.is_empty()
                                && key_env
                                    .bytes()
                                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                            "invalid key_env for backend {name}"
                        );
                    }
                }
                ProviderKind::Fixture { latency_ms } => ensure!(
                    *latency_ms <= backend.timeout_ms,
                    "fixture latency exceeds backend timeout"
                ),
            }
        }
        for (name, route) in &self.routes {
            ensure!(
                self.backends.contains_key(&route.backend),
                "route {name} names an unknown backend"
            );
            ensure!(!route.model.trim().is_empty(), "route {name} needs a model");
            ensure!(
                route.max_context_tokens > route.input_overhead_tokens,
                "bad context bounds for route {name}"
            );
            route.cost(
                route.max_context_tokens as u64,
                route.max_context_tokens as u64,
            )?;
        }
        Ok(())
    }
}

impl Route {
    pub fn cost(&self, input: u64, output: u64) -> Result<i64> {
        let input = u128::from(input) * u128::from(self.input_price);
        let output = u128::from(output) * u128::from(self.output_price);
        let total = input
            .checked_add(output)
            .context("route cost exceeds accounting range")?;
        i64::try_from(total.div_ceil(1_000_000)).context("route cost exceeds accounting range")
    }
}

pub fn parse_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).context("invalid Bifrost chat URL")?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    ensure!(
        url.host_str().is_some()
            && (url.scheme() == "https" || (url.scheme() == "http" && loopback)),
        "Bifrost requires HTTPS or loopback HTTP"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Bifrost chat URL cannot contain credentials, a query, or a fragment"
    );
    Ok(url)
}

pub fn load_token(name: &Option<String>) -> Result<Option<String>> {
    name.as_ref()
        .map(|name| {
            let key = env::var(name)
                .with_context(|| format!("configured Bifrost key variable {name} is missing"))?;
            ensure!(
                !key.trim().is_empty(),
                "configured Bifrost key variable {name} is empty"
            );
            Ok(key)
        })
        .transpose()
}
