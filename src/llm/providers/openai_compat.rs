use crate::config::ProviderConfig;
use crate::llm::{
    AnswerConfidence, CompletionRequest, CompletionResponse, EmbeddingProvider, EmbeddingRequest,
    EmbeddingResponse, LLMProvider, ProviderCapabilities, ProviderError, QualityTier,
    ToolCallRequest,
};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub struct OpenAICompatProvider {
    name: String,
    client: Client,
    base_url: String,
    api_key: String,
    model: String,
    caps: ProviderCapabilities,
    timeout: std::time::Duration,
    logprobs_config: Option<bool>,
    assumed_confidence: Option<f32>,
}

impl OpenAICompatProvider {
    pub fn new(
        name: &str,
        api_key: &str,
        model: &str,
        config: &ProviderConfig,
    ) -> Result<Self, String> {
        let base_url = config
            .base_url
            .clone()
            .ok_or("openai-compat provider requires base_url")?;
        let base_url = base_url.trim_end_matches('/').to_string();

        let is_local = base_url.contains("localhost")
            || base_url.contains("127.0.0.1")
            || base_url.contains("0.0.0.0");

        let caps = Self::build_caps(model, is_local, &config.capabilities);

        Ok(Self {
            name: name.to_string(),
            client: Client::new(),
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            caps,
            timeout: std::time::Duration::from_secs(config.timeout_secs.unwrap_or(60)),
            logprobs_config: config.logprobs,
            assumed_confidence: config.assumed_confidence,
        })
    }

    fn build_caps(
        model: &str,
        local: bool,
        overrides: &Option<crate::config::CapabilityOverride>,
    ) -> ProviderCapabilities {
        let mut caps = if local {
            ProviderCapabilities {
                max_context_tokens: 8_192,
                quality_tier: QualityTier::Balanced,
                local: true,
                cost_per_1k_input_tokens: 0.0,
                cost_per_1k_output_tokens: 0.0,
                ..Default::default()
            }
        } else {
            let is_fast = model.contains("8b")
                || model.contains("7b")
                || model.contains("3b")
                || model.contains("mini");
            ProviderCapabilities {
                max_context_tokens: 32_768,
                quality_tier: if is_fast {
                    QualityTier::Fast
                } else {
                    QualityTier::Balanced
                },
                local: false,
                cost_per_1k_input_tokens: 0.0001,
                cost_per_1k_output_tokens: 0.0001,
                ..Default::default()
            }
        };

        if let Some(ov) = overrides {
            if let Some(ctx) = ov.max_context_tokens {
                caps.max_context_tokens = ctx;
            }
            if let Some(qt) = &ov.quality_tier {
                caps.quality_tier = qt.clone();
            }
            if let Some(l) = ov.local {
                caps.local = l;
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

    /// Never let the configured API key leak through a provider error, in no
    /// JSON spelling either.
    fn redact_key(&self, text: String) -> String {
        if self.api_key.is_empty() {
            return text;
        }
        let quoted = serde_json::Value::from(self.api_key.as_str()).to_string();
        plain_escapes(&text.replace(&self.api_key, "[redacted]"))
            .replace(&self.api_key, "[redacted]")
            .replace(&quoted[1..quoted.len() - 1], "[redacted]")
    }

    fn send_error(&self, e: reqwest::Error) -> ProviderError {
        if e.is_timeout() {
            ProviderError::Timeout {
                secs: self.timeout.as_secs(),
            }
        } else if e.is_connect() {
            ProviderError::Unavailable {
                provider: self.name.clone(),
                reason: self.redact_key(format!("cannot connect to {}: {}", self.base_url, e)),
            }
        } else {
            ProviderError::Network(self.redact_key(e.to_string()))
        }
    }

    async fn http_error(
        &self,
        status: reqwest::StatusCode,
        http_resp: reqwest::Response,
        asked_logprobs: bool,
    ) -> ProviderError {
        if status == 429 {
            let retry_after = http_resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            return ProviderError::RateLimited {
                provider: self.name.clone(),
                retry_after_secs: retry_after,
            };
        }

        let body = http_resp.text().await.unwrap_or_default();
        let code = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| Some(v.pointer("/error/code")?.as_str()?.to_owned()));
        // Redact before shortening, or a key across the cut stays partly visible.
        let redacted = self.redact_key(body.trim().to_string());
        let text: String = redacted.chars().take(2000).collect();
        let message = if text.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {text}")
        };
        if code.as_deref() == Some("context_length_exceeded") {
            return ProviderError::ContextTooLong {
                tokens: 0,
                max: self.caps.max_context_tokens,
            };
        }
        // A refusal of `logprobs` itself: only when this request really
        // carried the field, on a 4xx other than 401/403/404 (429 is handled
        // above), and the whole body names the field.
        if asked_logprobs
            && status.is_client_error()
            && !matches!(status.as_u16(), 401 | 403 | 404)
            && redacted.to_ascii_lowercase().contains("logprobs")
        {
            return ProviderError::LogprobsRefused {
                provider: self.name.clone(),
                reason: message,
            };
        }

        ProviderError::Rejected {
            provider: self.name.clone(),
            reason: self.with_logprobs_hint(message, asked_logprobs),
        }
    }

    /// Only a request that carried `logprobs` can fail because of it.
    fn with_logprobs_hint(&self, reason: String, asked_logprobs: bool) -> String {
        if !asked_logprobs {
            return reason;
        }
        format!(
            "{reason} (hint: set `logprobs = false` under [providers.{}] if this endpoint does not support token probabilities)",
            self.name
        )
    }
}

/// `\/` and `\uXXXX` written as the character itself, so that each character
/// has one spelling, also in a body that is not complete JSON.
fn plain_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let escape = &rest[at + 1..];
        let code = escape
            .strip_prefix('u')
            .and_then(|hex| hex.get(..4))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        if let Some(c) = code {
            // A quote or backslash stays escaped, as in the usual spelling.
            if matches!(c, '"' | '\\') {
                out.push('\\');
            }
            out.push(c);
            rest = &escape[5..];
        } else if escape.starts_with('/') {
            rest = escape;
        } else {
            // Keep the escaped character, so that `\\` is not read twice.
            let next = escape.chars().next().map_or(0, char::len_utf8);
            out.push_str(&rest[at..at + 1 + next]);
            rest = &escape[next..];
        }
    }
    out.push_str(rest);
    out
}

// ── OpenAI wire types ─────────────────────────────────────────────────────────

#[derive(Serialize)]
struct OAITool<'a> {
    #[serde(rename = "type")]
    type_: &'static str,
    function: OAIToolFunction<'a>,
}

#[derive(Serialize)]
struct OAIToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

#[derive(Serialize)]
struct OAIRequest<'a> {
    model: &'a str,
    messages: Vec<OAIMessage<'a>>,
    max_tokens: u32,
    temperature: f32,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop: &'a [String],
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OAITool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logprobs: Option<bool>,
}

#[derive(Serialize)]
struct OAIMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct OAIResponse {
    choices: Vec<OAIChoice>,
    usage: OAIUsage,
    model: String,
}

#[derive(Deserialize)]
struct OAIChoice {
    message: OAIResponseMessage,
    /// Kept raw so an out-of-range number inside it cannot spoil the
    /// rest of the response; parsed apart in `confidence_from_logprobs`.
    #[serde(default)]
    logprobs: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
struct OAIResponseMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OAIToolCall>,
}

#[derive(Deserialize)]
struct OAIToolCall {
    id: String,
    function: OAIToolCallFunction,
}

#[derive(Deserialize)]
struct OAIToolCallFunction {
    name: String,
    arguments: String, // OpenAI returns arguments as a JSON string
}

#[derive(Deserialize)]
struct OAIUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
}

#[derive(Deserialize)]
struct OAIError {
    error: OAIErrorBody,
}

#[derive(Deserialize)]
struct OAIErrorBody {
    message: String,
    #[allow(dead_code)]
    code: Option<String>,
}

fn is_special_token(token: &str) -> bool {
    let token = token.trim();
    token.starts_with("<|") || (token.starts_with('<') && token.ends_with('>'))
}

/// The bytes a token contributes: its `bytes` array when that is a valid
/// array of byte values, else the UTF-8 bytes of its `token` text. A token
/// may hold only part of a character, in which case its text is a
/// replacement or an escape and only `bytes` joins back to the answer.
fn token_bytes(entry: &serde_json::Value) -> Vec<u8> {
    let text = || {
        entry
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .as_bytes()
            .to_vec()
    };
    if let Some(bytes) = entry.get("bytes").and_then(|v| v.as_array()) {
        if bytes
            .iter()
            .all(|byte| byte.as_u64().is_some_and(|byte| byte <= 255))
        {
            return bytes
                .iter()
                .map(|byte| byte.as_u64().unwrap() as u8)
                .collect();
        }
    }
    text()
}

/// Whether joined token text matches `content` when a run of U+FFFD stands
/// for non-ASCII characters, at most one per U+FFFD. Everything else must
/// match exactly and the tokens must cover the whole answer. One linear scan:
/// a run consumes the maximal run of non-ASCII characters that follows it.
fn fffd_matches(joined: &str, content: &str) -> bool {
    if !joined.contains('\u{FFFD}') {
        return false;
    }
    let mut joined = joined.chars().peekable();
    let mut content = content.chars().peekable();
    while let Some(c) = joined.next() {
        if c == '\u{FFFD}' {
            let mut pieces = 1;
            while joined.peek() == Some(&'\u{FFFD}') {
                joined.next();
                pieces += 1;
            }
            let mut consumed = 0;
            while let Some(&ch) = content.peek() {
                if ch.is_ascii() {
                    break;
                }
                content.next();
                consumed += 1;
            }
            if consumed == 0 || consumed > pieces {
                return false;
            }
        } else if content.next() != Some(c) {
            return false;
        }
    }
    content.next().is_none()
}

/// Geometric mean of the answer tokens' probabilities (#814). Missing,
/// malformed, out-of-range or unalignable data is unknown, never an error.
fn confidence_from_logprobs(
    content: &str,
    logprobs: Option<&serde_json::value::RawValue>,
) -> AnswerConfidence {
    let Some(logprobs) = logprobs else {
        return AnswerConfidence::unknown("endpoint returned no token probabilities");
    };
    let Ok(logprobs) = serde_json::from_str::<serde_json::Value>(logprobs.get()) else {
        return AnswerConfidence::unknown("token probabilities are missing or malformed");
    };
    let Some(entries) = logprobs.get("content").and_then(|v| v.as_array()) else {
        return AnswerConfidence::unknown("token probabilities are missing or malformed");
    };
    if entries.is_empty() {
        return AnswerConfidence::unknown("token probabilities are empty");
    }
    let mut tokens: Vec<(Vec<u8>, &str, f64)> = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            return AnswerConfidence::unknown("token probabilities are malformed");
        };
        let Some(token) = obj.get("token").and_then(|v| v.as_str()) else {
            return AnswerConfidence::unknown("token probabilities are malformed");
        };
        let Some(logprob) = obj.get("logprob").and_then(|v| v.as_f64()) else {
            return AnswerConfidence::unknown("token probabilities are malformed");
        };
        if !logprob.is_finite() || logprob > 0.0 {
            return AnswerConfidence::unknown(
                "token probability is not a finite value at or below 0",
            );
        }
        tokens.push((token_bytes(entry), token, logprob));
    }
    // A token contributing no bytes (`bytes: []` or empty text) must not
    // count in the mean and must not be the start of the answer.
    tokens.retain(|(bytes, _, _)| !bytes.is_empty());
    if tokens.is_empty() {
        return AnswerConfidence::unknown("token probabilities are empty");
    }
    if content.is_empty() {
        return AnswerConfidence::unknown("answer text is empty");
    }
    while tokens
        .last()
        .is_some_and(|(_, token, _)| is_special_token(token) && !content.contains(*token))
    {
        tokens.pop();
    }
    if tokens.is_empty() {
        return AnswerConfidence::unknown("token probabilities are empty");
    }
    let joined: Vec<u8> = tokens
        .iter()
        .flat_map(|(bytes, _, _)| bytes.iter().copied())
        .collect();
    let answer: &[(Vec<u8>, &str, f64)] = if joined.ends_with(content.as_bytes()) {
        let answer_start = joined.len() - content.len();
        let mut offset = 0usize;
        let mut start_idx = None;
        for (i, (bytes, _, _)) in tokens.iter().enumerate() {
            if offset == answer_start {
                start_idx = Some(i);
                break;
            }
            offset += bytes.len();
        }
        let Some(start_idx) = start_idx else {
            return AnswerConfidence::unknown(
                "answer tokens cannot be told apart from reasoning tokens",
            );
        };
        &tokens[start_idx..]
    } else if fffd_matches(&String::from_utf8_lossy(&joined), content) {
        // Only when the exact comparison fails and the joined tokens
        // contain U+FFFD: all tokens together cover the whole answer.
        &tokens[..]
    } else {
        return AnswerConfidence::unknown("token probabilities do not match the answer text");
    };
    if answer.is_empty() {
        return AnswerConfidence::unknown("token probabilities are empty");
    }
    let mean = answer.iter().map(|(_, _, logprob)| *logprob).sum::<f64>() / answer.len() as f64;
    let value = mean.exp();
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return AnswerConfidence::unknown("token probabilities produced no valid confidence");
    }
    AnswerConfidence::measured(value as f32)
}

// ── Implementation ────────────────────────────────────────────────────────────

#[async_trait]
impl LLMProvider for OpenAICompatProvider {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut messages: Vec<OAIMessage> = vec![];
        if let Some(sys) = &req.system {
            messages.push(OAIMessage {
                role: "system",
                content: sys,
            });
        }
        messages.push(OAIMessage {
            role: "user",
            content: &req.prompt,
        });

        let tools: Vec<OAITool> = req
            .tools
            .iter()
            .map(|t| OAITool {
                type_: "function",
                function: OAIToolFunction {
                    name: &t.name,
                    description: &t.description,
                    parameters: &t.input_schema,
                },
            })
            .collect();

        let tool_choice = if tools.is_empty() { None } else { Some("auto") };
        let ask_logprobs = req.logprobs && self.logprobs_config != Some(false);

        let body = OAIRequest {
            model: &self.model,
            messages,
            max_tokens: req.max_tokens,
            temperature: req.temperature,
            stop: &req.stop_sequences,
            stream: false,
            tools,
            tool_choice,
            logprobs: ask_logprobs.then_some(true),
        };

        let url = format!("{}/chat/completions", self.base_url);
        let start = Instant::now();

        let http_resp = self
            .client
            .post(&url)
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| self.send_error(e))?;

        let status = http_resp.status();
        let latency_ms = start.elapsed().as_millis() as u64;

        if !status.is_success() {
            return Err(self.http_error(status, http_resp, ask_logprobs).await);
        }

        let body_text = http_resp
            .text()
            .await
            .map_err(|e| ProviderError::InvalidResponse {
                provider: self.name.clone(),
                reason: e.to_string(),
            })?;
        let resp: OAIResponse =
            serde_json::from_str(&body_text).map_err(|e| ProviderError::InvalidResponse {
                provider: self.name.clone(),
                reason: self.with_logprobs_hint(e.to_string(), ask_logprobs),
            })?;

        let first_choice = resp.choices.into_iter().next();

        let content = first_choice
            .as_ref()
            .and_then(|c| c.message.content.clone())
            .unwrap_or_default();
        let logprobs = first_choice.as_ref().and_then(|c| c.logprobs.clone());

        let tool_calls: Vec<ToolCallRequest> = first_choice
            .map(|c| {
                c.message
                    .tool_calls
                    .into_iter()
                    .filter_map(|tc| {
                        let arguments: serde_json::Value =
                            serde_json::from_str(&tc.function.arguments).ok()?;
                        Some(ToolCallRequest {
                            id: tc.id,
                            name: tc.function.name,
                            arguments,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let tokens_in = resp.usage.prompt_tokens;
        let tokens_out = resp.usage.completion_tokens;
        let cost_usd = (tokens_in as f32 / 1000.0) * self.caps.cost_per_1k_input_tokens
            + (tokens_out as f32 / 1000.0) * self.caps.cost_per_1k_output_tokens;
        let base_confidence = if !tool_calls.is_empty() {
            AnswerConfidence::unknown("answer contains a tool call")
        } else if !ask_logprobs {
            AnswerConfidence::unknown("no token probabilities were requested")
        } else {
            confidence_from_logprobs(&content, logprobs.as_deref())
        };
        let confidence = base_confidence.with_assumed(self.assumed_confidence);

        Ok(CompletionResponse {
            content,
            tool_calls,
            tokens_in,
            tokens_out,
            latency_ms,
            model_used: resp.model,
            provider_name: self.name.clone(),
            cost_usd,
            confidence,
        })
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        let url = format!("{}/models", self.base_url);
        let http_resp = self
            .client
            .get(&url)
            .header("authorization", format!("Bearer {}", self.api_key))
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|e| self.send_error(e))?;

        let status = http_resp.status();
        if status.is_success() || status == 404 || status == 405 {
            Ok(())
        } else {
            Err(self.http_error(status, http_resp, false).await)
        }
    }
}

// ── OpenAI-compatible Embedding Provider ─────────────────────────────────────

pub struct OpenAICompatEmbeddingProvider {
    name: String,
    client: Client,
    base_url: String,
    api_key: String,
    model: String,
    dimensions: usize,
    cost_per_1k_tokens: f32,
    timeout: std::time::Duration,
}

impl OpenAICompatEmbeddingProvider {
    pub fn new(
        name: &str,
        api_key: &str,
        model: &str,
        base_url: &str,
        dimensions: usize,
        cost_per_1k_tokens: f32,
        timeout_secs: u64,
    ) -> Self {
        Self {
            name: name.to_string(),
            client: Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            dimensions,
            cost_per_1k_tokens,
            timeout: std::time::Duration::from_secs(timeout_secs),
        }
    }
}

#[derive(Serialize)]
struct OAIEmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct OAIEmbeddingResponse {
    data: Vec<OAIEmbeddingData>,
    usage: OAIEmbeddingUsage,
    model: String,
}

#[derive(Deserialize)]
struct OAIEmbeddingData {
    embedding: Vec<f32>,
    #[allow(dead_code)]
    index: usize,
}

#[derive(Deserialize)]
struct OAIEmbeddingUsage {
    prompt_tokens: u32,
    #[allow(dead_code)]
    total_tokens: u32,
}

#[async_trait]
impl EmbeddingProvider for OpenAICompatEmbeddingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn embedding_dimensions(&self) -> usize {
        self.dimensions
    }

    fn cost_per_1k_tokens(&self) -> f32 {
        self.cost_per_1k_tokens
    }

    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        let body = OAIEmbeddingRequest {
            model: request.model.as_deref().unwrap_or(&self.model),
            input: &request.texts,
        };

        let url = format!("{}/embeddings", self.base_url);

        let http_resp = self
            .client
            .post(&url)
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ProviderError::Timeout {
                        secs: self.timeout.as_secs(),
                    }
                } else if e.is_connect() {
                    ProviderError::Unavailable {
                        provider: self.name.clone(),
                        reason: format!("cannot connect to {}: {}", self.base_url, e),
                    }
                } else {
                    ProviderError::Network(e.to_string())
                }
            })?;

        let status = http_resp.status();

        if status == 429 {
            let retry_after = http_resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            return Err(ProviderError::RateLimited {
                provider: self.name.clone(),
                retry_after_secs: retry_after,
            });
        }

        if !status.is_success() {
            let err: OAIError = http_resp.json().await.unwrap_or(OAIError {
                error: OAIErrorBody {
                    message: format!("HTTP {}", status),
                    code: None,
                },
            });
            return Err(ProviderError::Rejected {
                provider: self.name.clone(),
                reason: err.error.message,
            });
        }

        let resp: OAIEmbeddingResponse =
            http_resp
                .json()
                .await
                .map_err(|e| ProviderError::InvalidResponse {
                    provider: self.name.clone(),
                    reason: e.to_string(),
                })?;

        let tokens_used = resp.usage.prompt_tokens;
        let cost_usd = (tokens_used as f32 / 1000.0) * self.cost_per_1k_tokens;

        let mut embeddings: Vec<Vec<f32>> = resp.data.into_iter().map(|d| d.embedding).collect();

        // Sort by index to ensure order matches input
        // (OpenAI API may return embeddings out of order)
        embeddings.truncate(request.texts.len());

        Ok(EmbeddingResponse {
            embeddings,
            model_used: resp.model,
            tokens_used,
            cost_usd,
        })
    }
}
