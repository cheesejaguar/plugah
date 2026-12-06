use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use plugah_domain::MAX_DOCUMENT_BYTES;
use reqwest::{Client, Url, header};
use serde_json::{Value, json};

use crate::{
    config::{Config, OutputField, ProviderKind, Route, load_token, parse_url},
    planning, tools,
};

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub system: String,
    pub input: Value,
    pub output_schema: Value,
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone, Copy)]
pub enum Usage {
    Known { input: u64, output: u64 },
    Uncharged,
    Unknown,
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
    pub retry_after: Duration,
}

impl Failure {
    pub fn new(message: impl Into<String>, retry: bool) -> Self {
        Self {
            message: message.into(),
            retry,
            retry_after: Duration::from_millis(100),
        }
    }
}

pub struct Completion {
    pub result: std::result::Result<Value, Failure>,
    pub usage: Usage,
}

impl Completion {
    fn failed(message: impl Into<String>, retry: bool, usage: Usage) -> Self {
        Self {
            result: Err(Failure::new(message, retry)),
            usage,
        }
    }
}

enum Endpoint {
    Bifrost {
        url: Url,
        key: Option<header::HeaderValue>,
    },
    Fixture {
        latency: Duration,
    },
}

pub struct Providers {
    client: Client,
    endpoints: BTreeMap<String, Endpoint>,
}

impl Providers {
    pub fn new(config: &Config) -> Result<Self> {
        config.validate()?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        let mut endpoints = BTreeMap::new();
        for (name, backend) in &config.backends {
            let endpoint = match &backend.provider {
                ProviderKind::Fixture { latency_ms } => Endpoint::Fixture {
                    latency: Duration::from_millis(*latency_ms),
                },
                ProviderKind::Bifrost { chat_url, key_env } => Endpoint::Bifrost {
                    url: parse_url(chat_url)?,
                    key: load_token(key_env)?
                        .map(|key| {
                            let mut header =
                                header::HeaderValue::from_str(&format!("Bearer {key}"))
                                    .context("invalid Bifrost key")?;
                            header.set_sensitive(true);
                            Ok::<_, anyhow::Error>(header)
                        })
                        .transpose()?,
                },
            };
            endpoints.insert(name.clone(), endpoint);
        }
        Ok(Self { client, endpoints })
    }

    pub async fn complete(
        &self,
        route: &Route,
        request: &ModelRequest,
        timeout: Duration,
    ) -> Completion {
        let Some(endpoint) = self.endpoints.get(&route.backend) else {
            return Completion::failed("unknown model backend", false, Usage::Uncharged);
        };
        match tokio::time::timeout(timeout, self.send(endpoint, route, request)).await {
            Ok(response) => response,
            Err(_) => Completion::failed("provider deadline exceeded", true, Usage::Unknown),
        }
    }

    async fn send(&self, endpoint: &Endpoint, route: &Route, request: &ModelRequest) -> Completion {
        let Endpoint::Bifrost { url, key } = endpoint else {
            let Endpoint::Fixture { latency } = endpoint else {
                unreachable!()
            };
            tokio::time::sleep(*latency).await;
            let result =
                fixture(&request.input).map_err(|error| Failure::new(error.to_string(), false));
            return Completion {
                result,
                usage: Usage::Uncharged,
            };
        };
        let mut body = json!({
            "model": route.model, "stream": false,
            "messages": [{"role": "system", "content": request.system}, {"role": "user", "content": request.input.to_string()}]
        });
        let field = match route.output_field {
            OutputField::MaxTokens => "max_tokens",
            OutputField::MaxCompletionTokens => "max_completion_tokens",
        };
        body[field] = json!(request.max_output_tokens);
        if route.json_schema_mode {
            body["response_format"] = json!({
                "type":"json_schema",
                "json_schema":{"name":"plugah_output","schema":request.output_schema,"strict":true}
            });
        } else if route.json_mode {
            body["response_format"] = json!({"type":"json_object"});
        }
        let mut outgoing = self.client.post(url.clone()).json(&body);
        if let Some(key) = key {
            outgoing = outgoing.header(header::AUTHORIZATION, key.clone());
        }
        let mut response = match outgoing.send().await {
            Ok(response) => response,
            Err(error) if error.is_connect() => {
                return Completion::failed("could not connect to Bifrost", true, Usage::Uncharged);
            }
            Err(_) => {
                return Completion::failed("Bifrost transport interrupted", true, Usage::Unknown);
            }
        };
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let uncharged = matches!(code, 400 | 401 | 403 | 404 | 422 | 429);
            let usage = if uncharged {
                Usage::Uncharged
            } else {
                Usage::Unknown
            };
            let mut failure = Failure::new(
                format!("Bifrost HTTP {code}"),
                code == 429 || code == 408 || status.is_server_error(),
            );
            if let Some(value) = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|header| header.to_str().ok())
            {
                failure.retry_after = retry_delay(value).unwrap_or(failure.retry_after);
            }
            return Completion {
                result: Err(failure),
                usage,
            };
        }
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_DOCUMENT_BYTES => {
                    bytes.extend_from_slice(&chunk)
                }
                Ok(Some(_)) => {
                    return Completion::failed(
                        "Bifrost response exceeds size limit",
                        false,
                        Usage::Unknown,
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    return Completion::failed(
                        "Bifrost response interrupted",
                        true,
                        Usage::Unknown,
                    );
                }
            }
        }
        let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
            return Completion::failed(
                "Bifrost returned malformed response JSON",
                true,
                Usage::Unknown,
            );
        };
        let usage = match (
            body["usage"]["prompt_tokens"].as_u64(),
            body["usage"]["completion_tokens"].as_u64(),
        ) {
            (Some(input), Some(output)) => Usage::Known { input, output },
            _ => Usage::Unknown,
        };
        let choice = &body["choices"][0];
        if choice["finish_reason"].as_str() == Some("length") {
            return Completion::failed("Bifrost model output was truncated", true, usage);
        }
        let value = choice["message"]["content"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        match value {
            Some(value) => Completion {
                result: Ok(value),
                usage,
            },
            None => Completion::failed("Bifrost model did not return a JSON value", true, usage),
        }
    }
}

fn retry_delay(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|date| date.duration_since(SystemTime::now()).unwrap_or_default())
}

fn fixture(input: &Value) -> Result<Value> {
    if input.get("draft").is_some() {
        return Ok(json!({"accepted": true, "feedback": "Contract satisfied"}));
    }
    let data = &input["data"];
    match data["stage"].as_str() {
        Some("discovery") => Ok(
            json!({"questions": ["What evidence should the project deliver?", "Which constraints need explicit acceptance criteria?"]}),
        ),
        Some("planning") => {
            let count = data["specialists"].as_u64().unwrap_or(4) as usize;
            let route = data["default_route"]
                .as_str()
                .context("missing planning route")?;
            let plan = planning::inventory(count, route, false)?;
            Ok(serde_json::to_value(plan.organization)?)
        }
        _ if data.get("sku").is_some() => tools::inspect(data),
        _ if input["dependencies"]
            .as_object()
            .is_some_and(|deps| !deps.is_empty()) =>
        {
            tools::summarize(&input["dependencies"])
        }
        _ => Ok(data.clone()),
    }
}
