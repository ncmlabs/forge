// FORGE LLM backend abstraction
// See issue #8 and providers.md for full specification

pub mod cost_tracker;
pub mod fixtures;
pub mod providers;
pub mod registry;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

// ── Capability hints ──────────────────────────────────────────────────────────
// Used in FORGE source: `reason "..." with quality: high, local_only: true`
// The runtime finds the best provider that satisfies these constraints.

#[derive(Debug, Clone, Default)]
pub struct CapabilityHint {
    pub min_context_tokens: Option<u32>,
    pub quality: Option<QualityTier>,
    pub local_only: bool,
    pub max_cost_per_call: Option<f32>,
    pub provider_name: Option<String>,
    /// Routing phase (#361). When set, the registry consults the configured
    /// `[llm.routing]` table to pick a provider chain. `provider_name` still
    /// wins over `phase` when both are set — explicit pin beats config.
    pub phase: Option<String>,
}

#[derive(Debug, Clone, PartialEq, PartialOrd, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityTier {
    Fast,
    Balanced,
    High,
}

// ── Provider capabilities ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ProviderCapabilities {
    pub max_context_tokens: u32,
    pub quality_tier: QualityTier,
    pub local: bool,
    pub cost_per_1k_input_tokens: f32,
    pub cost_per_1k_output_tokens: f32,
    pub supports_streaming: bool,
    pub supports_function_calling: bool,
    pub supports_json_mode: bool,
    pub max_output_tokens: u32,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            max_context_tokens: 8_192,
            quality_tier: QualityTier::Balanced,
            local: false,
            cost_per_1k_input_tokens: 0.001,
            cost_per_1k_output_tokens: 0.001,
            supports_streaming: true,
            supports_function_calling: true,
            supports_json_mode: true,
            max_output_tokens: 4_096,
        }
    }
}

// ── Request / Response ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub prompt: String,
    pub system: Option<String>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub stop_sequences: Vec<String>,
    pub json_mode: bool,
    pub tools: Vec<ToolDefinition>,
    /// Ask an OpenAI-compatible provider for token log probabilities. The
    /// generic flag is narrowed by the provider's own config; the registry
    /// clears it for a provider that refused the field (#814). A skill run
    /// clears it after its first tool call.
    pub logprobs: bool,
}

impl CompletionRequest {
    pub fn simple(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            system: None,
            max_tokens: 4096,
            temperature: 0.7,
            stop_sequences: vec![],
            json_mode: false,
            tools: vec![],
            logprobs: true,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_temperature(mut self, t: f32) -> Self {
        self.temperature = t;
        self
    }

    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }
}

// ── Answer confidence (#814) ──────────────────────────────────────────────────

/// Where a model answer's confidence came from. `Unknown` carries the reason
/// it has no number; the trace and new recordings store both (#814).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfidenceOrigin {
    Measured,
    Unknown {
        reason: String,
    },
    Config,
    Mock,
    Estimate,
    /// A `classify` answer outside its labels: 0.0 by the label rule (#814).
    Label,
}

impl ConfidenceOrigin {
    pub fn name(&self) -> &'static str {
        match self {
            ConfidenceOrigin::Measured => "measured",
            ConfidenceOrigin::Unknown { .. } => "unknown",
            ConfidenceOrigin::Config => "config",
            ConfidenceOrigin::Mock => "mock",
            ConfidenceOrigin::Estimate => "estimate",
            ConfidenceOrigin::Label => "label",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            ConfidenceOrigin::Unknown { reason } => Some(reason),
            _ => None,
        }
    }
}

/// A model answer's confidence: a number measured or set, or unknown with the
/// reason. Unknown is a state of its own, never a number (#814).
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerConfidence {
    pub value: Option<f32>,
    pub origin: ConfidenceOrigin,
}

impl AnswerConfidence {
    pub const fn measured(value: f32) -> Self {
        Self {
            value: Some(value),
            origin: ConfidenceOrigin::Measured,
        }
    }

    pub const fn mock(value: f32) -> Self {
        Self {
            value: Some(value),
            origin: ConfidenceOrigin::Mock,
        }
    }

    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            value: None,
            origin: ConfidenceOrigin::Unknown {
                reason: reason.into(),
            },
        }
    }

    /// Fill an unknown value with the provider's `assumed_confidence`. A
    /// measured or mock value is never replaced (#814).
    pub fn with_assumed(self, assumed: Option<f32>) -> Self {
        match (self.value, assumed) {
            (None, Some(value)) => Self {
                value: Some(value),
                origin: ConfidenceOrigin::Config,
            },
            _ => self,
        }
    }

    /// Lower the value to `max` without changing where it came from. Unknown
    /// stays unknown (#814).
    pub fn capped_to(mut self, max: f32) -> Self {
        if let Some(value) = self.value {
            self.value = Some(value.min(max));
        }
        self
    }

    pub fn is_old_estimate(&self) -> bool {
        matches!(self.origin, ConfidenceOrigin::Estimate)
    }
}

#[derive(Debug, Clone)]
pub struct CompletionResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub latency_ms: u64,
    pub model_used: String,
    pub provider_name: String,
    pub cost_usd: f32,
    pub confidence: AnswerConfidence,
}

// ── Error types ───────────────────────────────────────────────────────────────

#[derive(Debug, Error, Clone)]
pub enum ProviderError {
    /// `forge.config.toml` cannot serve a request as written — a
    /// `[llm.routing]` phase with an empty chain or a name no `[providers.*]`
    /// entry defines (#503), collected across every bad phase (#509). Not an
    /// `Unavailable` provider: nothing was ever called, and the message must
    /// not claim a provider is down when the config is what is wrong.
    #[error("invalid [llm] configuration: {reason}")]
    InvalidConfig { reason: String },

    #[error("provider '{provider}' is unavailable: {reason}")]
    Unavailable { provider: String, reason: String },

    #[error("rate limited by '{provider}', retry after {retry_after_secs}s")]
    RateLimited {
        provider: String,
        retry_after_secs: u64,
    },

    #[error("request exceeded context window ({tokens} tokens, max {max})")]
    ContextTooLong { tokens: u32, max: u32 },

    #[error("provider '{provider}' rejected request: {reason}")]
    Rejected { provider: String, reason: String },

    /// The endpoint refused a request that really carried `logprobs`, on an
    /// eligible 4xx, naming the field in its error body (#814). Only the
    /// registry acts on this variant: it repeats once without the field.
    /// It must not leave the registry except as a budget error.
    #[error("provider '{provider}' refused logprobs: {reason}")]
    LogprobsRefused { provider: String, reason: String },

    #[error("cost limit exceeded: estimated ${estimate:.4}, budget ${budget:.4}")]
    BudgetExceeded { estimate: f32, budget: f32 },

    #[error("no provider satisfies capability requirements: {requirements}")]
    NoSatisfyingProvider { requirements: String },

    #[error("provider '{provider}' returned invalid response: {reason}")]
    InvalidResponse { provider: String, reason: String },

    #[error("request timed out after {secs}s")]
    Timeout { secs: u64 },

    #[error("network error: {0}")]
    Network(String),

    /// Fixture record/replay failure (#478). The message is already user-facing.
    #[error("{0}")]
    Fixture(String),

    /// The shared run budget stopped a provider attempt before dispatch (#602).
    #[error("{0}")]
    Budget(#[from] crate::llm::cost_tracker::BudgetError),
}

// ── Tool-use types (issue #40 — skill bridge) ───────────────────────────────

/// Definition of a tool the LLM can call during skill execution.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// A tool call requested by the LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

// ── The trait every provider implements ────────────────────────────────────────

#[async_trait]
pub trait LLMProvider: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> &ProviderCapabilities;

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError>;

    /// Default: no check is made. A provider that can check connectivity
    /// without spending money overrides this.
    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn estimate_cost(&self, prompt_tokens: u32, max_output_tokens: u32) -> f32 {
        let caps = self.capabilities();
        let input_cost = (prompt_tokens as f32 / 1000.0) * caps.cost_per_1k_input_tokens;
        let output_cost = (max_output_tokens as f32 / 1000.0) * caps.cost_per_1k_output_tokens;
        input_cost + output_cost
    }
}

pub type BoxedProvider = Arc<dyn LLMProvider>;

// ── Embedding types ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct EmbeddingRequest {
    pub texts: Vec<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EmbeddingResponse {
    pub embeddings: Vec<Vec<f32>>,
    pub model_used: String,
    pub tokens_used: u32,
    pub cost_usd: f32,
}

/// Separate trait for embedding providers — not all LLM providers support embeddings
/// (e.g., Anthropic does not). This avoids forcing unsupported stubs on every provider.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn name(&self) -> &str;
    fn embedding_dimensions(&self) -> usize;
    /// Price per 1K tokens for budget admission. Unknown providers default to
    /// a positive price (treated as paid); free providers return `0.0`.
    fn cost_per_1k_tokens(&self) -> f32 {
        0.001
    }
    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError>;
}

pub type BoxedEmbeddingProvider = Arc<dyn EmbeddingProvider>;
