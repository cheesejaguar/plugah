use std::{env, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use ureq::{Agent, http::Uri};

pub struct Bifrost {
    http: Agent,
    endpoint: String,
    model: String,
    token: Option<String>,
}

impl Bifrost {
    pub fn from_env() -> Result<Self> {
        let endpoint = env::var("BIFROST_CHAT_URL")
            .context("set BIFROST_CHAT_URL to the full chat completions URL")?;
        let uri = endpoint
            .parse::<Uri>()
            .context("invalid BIFROST_CHAT_URL")?;
        let loopback = matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(
            uri.host().is_some()
                && uri.query().is_none()
                && (uri.scheme_str() == Some("https")
                    || (loopback && uri.scheme_str() == Some("http"))),
            "BIFROST_CHAT_URL must use HTTPS or loopback HTTP, with no query parameters"
        );
        let model = env::var("BIFROST_MODEL")
            .context("set BIFROST_MODEL to the configured provider/model")?;
        ensure!(!model.trim().is_empty(), "BIFROST_MODEL is empty");
        let token = match env::var("BIFROST_API_KEY") {
            Ok(value) if !value.is_empty() => Some(value),
            Ok(_) | Err(env::VarError::NotPresent) => None,
            Err(error) => return Err(error.into()),
        };
        let http = Agent::new_with_config(
            Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(5)))
                .timeout_global(Some(Duration::from_secs(90)))
                .max_redirects(0)
                .build(),
        );

        Ok(Self {
            http,
            endpoint,
            model,
            token,
        })
    }

    pub async fn complete(
        self: Arc<Self>,
        permits: Arc<Semaphore>,
        instructions: &'static str,
        input: String,
        max_tokens: u32,
    ) -> Result<String> {
        let permit = permits.acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.request(instructions, &input, max_tokens)
        })
        .await
        .context("Bifrost HTTP task failed")?
    }

    fn request(&self, instructions: &str, input: &str, max_tokens: u32) -> Result<String> {
        let mut request = self.http.post(&self.endpoint);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request
            .send_json(json!({
                "model": self.model,
                "stream": false,
                "max_tokens": max_tokens,
                "messages": [
                    {"role": "system", "content": instructions},
                    {"role": "user", "content": input}
                ]
            }))
            .context("Bifrost chat request failed")?;
        ensure!(
            response.status().is_success(),
            "Bifrost returned HTTP {}",
            response.status()
        );
        let reply: Value = response
            .body_mut()
            .with_config()
            .limit(65_536)
            .read_json()
            .context("invalid Bifrost chat response")?;
        let choice = &reply["choices"][0];
        ensure!(
            choice["finish_reason"].as_str() != Some("length"),
            "Bifrost model output was truncated"
        );
        choice["message"]["content"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .context("Bifrost response contained no assistant text")
    }
}
