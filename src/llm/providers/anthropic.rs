use crate::config::ProviderConfig;
use crate::llm::{
    AnswerConfidence, CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities,
    ProviderError, QualityTier, ToolCallRequest,
};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub struct AnthropicProvider {
    name: String,
    client: Client,
    host: String,
    api_key: String,
    model: String,
    caps: ProviderCapabilities,
    timeout: std::time::Duration,
    assumed_confidence: Option<f32>,
}

impl AnthropicProvider {
    pub fn new(
        name: &str,
        api_key: &str,
        model: &str,
        config: &ProviderConfig,
    ) -> Result<Self, String> {
        let caps = Self::caps_for_model(model, &config.capabilities);
        Ok(Self {
            name: name.to_string(),
            client: Client::new(),
            host: "https://api.anthropic.com".to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            caps,
            timeout: std::time::Duration::from_secs(config.timeout_secs.unwrap_or(30)),
            assumed_confidence: config.assumed_confidence,
        })
    }

    fn caps_for_model(
        model: &str,
        overrides: &Option<crate::config::CapabilityOverride>,
    ) -> ProviderCapabilities {
        let mut caps = match model {
            m if m.contains("haiku") => ProviderCapabilities {
                max_context_tokens: 200_000,
                quality_tier: QualityTier::Fast,
                cost_per_1k_input_tokens: 0.00025,
                cost_per_1k_output_tokens: 0.00125,
                ..Default::default()
            },
            m if m.contains("sonnet") => ProviderCapabilities {
                max_context_tokens: 200_000,
                quality_tier: QualityTier::Balanced,
                cost_per_1k_input_tokens: 0.003,
                cost_per_1k_output_tokens: 0.015,
                ..Default::default()
            },
            m if m.contains("opus") => ProviderCapabilities {
                max_context_tokens: 200_000,
                quality_tier: QualityTier::High,
                cost_per_1k_input_tokens: 0.015,
                cost_per_1k_output_tokens: 0.075,
                ..Default::default()
            },
            _ => ProviderCapabilities::default(),
        };

        if let Some(ov) = overrides {
            if let Some(ctx) = ov.max_context_tokens {
                caps.max_context_tokens = ctx;
            }
            if let Some(qt) = &ov.quality_tier {
                caps.quality_tier = qt.clone();
            }
            if let Some(c) = ov.cost_per_1k_input {
                caps.cost_per_1k_input_tokens = c;
            }
            if let Some(c) = ov.cost_per_1k_output {
                caps.cost_per_1k_output_tokens = c;
            }
        }

        caps
    }

    /// Never let the configured API key leak through a provider error.
    fn redact_key(&self, text: String) -> String {
        if self.api_key.is_empty() {
            text
        } else {
            text.replace(&self.api_key, "[redacted]")
        }
    }

    fn send_error(&self, e: reqwest::Error) -> ProviderError {
        if e.is_timeout() {
            ProviderError::Timeout {
                secs: self.timeout.as_secs(),
            }
        } else {
            ProviderError::Network(self.redact_key(e.to_string()))
        }
    }

    async fn http_error(
        &self,
        status: reqwest::StatusCode,
        http_resp: reqwest::Response,
    ) -> ProviderError {
        if status == 429 {
            let retry_after = http_resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(60);
            return ProviderError::RateLimited {
                provider: self.name.clone(),
                retry_after_secs: retry_after,
            };
        }

        let err: AnthropicError = http_resp.json().await.unwrap_or(AnthropicError {
            error: AnthropicErrorBody {
                type_: "unknown".to_string(),
                message: format!("HTTP {}", status),
            },
        });
        ProviderError::Rejected {
            provider: self.name.clone(),
            reason: self.redact_key(err.error.message),
        }
    }
}

// ── Anthropic wire types ──────────────────────────────────────────────────────

#[derive(Serialize)]
struct AnthropicTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a serde_json::Value,
}

#[derive(Serialize)]
struct AnthropicToolChoice {
    #[serde(rename = "type")]
    type_: String,
}

#[derive(Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    messages: Vec<AnthropicMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    temperature: f32,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop_sequences: &'a [String],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<AnthropicToolChoice>,
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicContent>,
    usage: AnthropicUsage,
    model: String,
}

#[derive(Deserialize)]
struct AnthropicContent {
    #[serde(rename = "type")]
    type_: String,
    text: Option<String>,
    // Present on tool_use content blocks:
    id: Option<String>,
    name: Option<String>,
    input: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
}

#[derive(Deserialize)]
struct AnthropicError {
    error: AnthropicErrorBody,
}

#[derive(Deserialize)]
struct AnthropicErrorBody {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    type_: String,
    message: String,
}

// ── Implementation ────────────────────────────────────────────────────────────

#[async_trait]
impl LLMProvider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }
    fn logprobs_enabled(&self) -> bool {
        false
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let tools: Vec<AnthropicTool> = req
            .tools
            .iter()
            .map(|t| AnthropicTool {
                name: &t.name,
                description: &t.description,
                input_schema: &t.input_schema,
            })
            .collect();

        let tool_choice = if tools.is_empty() {
            None
        } else {
            Some(AnthropicToolChoice {
                type_: "auto".to_string(),
            })
        };

        let body = AnthropicRequest {
            model: &self.model,
            max_tokens: req.max_tokens,
            messages: vec![AnthropicMessage {
                role: "user",
                content: &req.prompt,
            }],
            system: req.system.as_deref(),
            temperature: req.temperature,
            stop_sequences: &req.stop_sequences,
            tools,
            tool_choice,
        };

        let start = Instant::now();

        let http_resp = self
            .client
            .post(format!("{}/v1/messages", self.host))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| self.send_error(e))?;

        let status = http_resp.status();
        let latency_ms = start.elapsed().as_millis() as u64;

        if !status.is_success() {
            return Err(self.http_error(status, http_resp).await);
        }

        let resp: AnthropicResponse =
            http_resp
                .json()
                .await
                .map_err(|e| ProviderError::InvalidResponse {
                    provider: self.name.clone(),
                    reason: e.to_string(),
                })?;

        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<ToolCallRequest> = Vec::new();

        for block in resp.content {
            match block.type_.as_str() {
                "text" => {
                    if let Some(text) = block.text {
                        text_parts.push(text);
                    }
                }
                "tool_use" => {
                    if let (Some(id), Some(name), Some(input)) = (block.id, block.name, block.input)
                    {
                        tool_calls.push(ToolCallRequest {
                            id,
                            name,
                            arguments: input,
                        });
                    }
                }
                _ => {}
            }
        }

        let content = text_parts.join("\n");

        let tokens_in = resp.usage.input_tokens;
        let tokens_out = resp.usage.output_tokens;
        let cost_usd = (tokens_in as f32 / 1000.0) * self.caps.cost_per_1k_input_tokens
            + (tokens_out as f32 / 1000.0) * self.caps.cost_per_1k_output_tokens;

        Ok(CompletionResponse {
            content,
            tool_calls,
            tokens_in,
            tokens_out,
            latency_ms,
            model_used: resp.model,
            provider_name: self.name.clone(),
            cost_usd,
            confidence: AnswerConfidence::unknown("Anthropic returns no token probabilities")
                .with_assumed(self.assumed_confidence),
        })
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        let http_resp = self
            .client
            .get(format!("{}/v1/models", self.host))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|e| self.send_error(e))?;

        let status = http_resp.status();
        if status.is_success() || status == 404 || status == 405 {
            Ok(())
        } else {
            Err(self.http_error(status, http_resp).await)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }
    }

    fn config() -> ProviderConfig {
        ProviderConfig {
            type_: "anthropic".to_string(),
            model: Some("claude-sonnet".to_string()),
            base_url: None,
            api_key: None,
            // Windows retries a refused loopback connection for about 2 s.
            timeout_secs: Some(10),
            fallback: None,
            capabilities: None,
            headers: None,
            logprobs: None,
            assumed_confidence: None,
        }
    }

    async fn spawn_models_listener(
        status: u16,
        body: &'static str,
    ) -> (String, oneshot::Receiver<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&buf);
            let mut lines = text.split("\r\n");
            let mut first = lines.next().unwrap_or("").split_whitespace();
            let method = first.next().unwrap_or("").to_string();
            let path = first.next().unwrap_or("").to_string();
            let headers = lines
                .filter_map(|line| {
                    line.split_once(':')
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                })
                .collect();
            let reason = match status {
                200 => "OK",
                401 => "Unauthorized",
                404 => "Not Found",
                405 => "Method Not Allowed",
                500 => "Internal Server Error",
                _ => "Status",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = tx.send(CapturedRequest {
                method,
                path,
                headers,
            });
        });
        (format!("http://{addr}"), rx)
    }

    fn provider_at(host: String, api_key: &str) -> AnthropicProvider {
        let mut provider =
            AnthropicProvider::new("test-provider", api_key, "claude-sonnet", &config()).unwrap();
        provider.host = host;
        provider
    }

    fn unused_local_host() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn anthropic_health_check_statuses_and_request() {
        let api_key = "secret-key";
        for (status, healthy) in [
            (200, true),
            (404, true),
            (405, true),
            (401, false),
            (500, false),
        ] {
            let body = if status == 401 {
                r#"{"error":{"type":"authentication_error","message":"invalid key secret-key"}}"#
            } else {
                r#"{"error":{"type":"api_error","message":"request failed"}}"#
            };
            let (host, rx) = spawn_models_listener(status, body).await;
            let provider = provider_at(host, api_key);

            let result = provider.health_check().await;
            assert_eq!(result.is_ok(), healthy, "status {status}: {result:?}");
            if let Err(err) = result {
                assert!(
                    !err.to_string().contains(api_key),
                    "key leaked in error: {err}"
                );
            }

            let request = rx.await.expect("listener accepted no request");
            assert_eq!(request.method, "GET", "health check must not POST");
            assert_eq!(request.path, "/v1/models");
            assert_eq!(request.header("x-api-key"), Some(api_key));
            assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
        }
    }

    #[tokio::test]
    async fn anthropic_health_check_connection_refused_is_error() {
        let api_key = "secret-key";
        let provider = provider_at(unused_local_host(), api_key);

        let err = provider
            .health_check()
            .await
            .expect_err("connection refused must fail the health check");
        assert!(
            matches!(err, ProviderError::Network(_)),
            "unexpected error: {err:?}"
        );
        assert!(
            !err.to_string().contains(api_key),
            "key leaked in error: {err}"
        );
    }
}
