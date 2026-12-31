use crate::llm::{
    AnswerConfidence, CompletionRequest, CompletionResponse, EmbeddingProvider, EmbeddingRequest,
    EmbeddingResponse, LLMProvider, ProviderCapabilities, ProviderError, QualityTier,
    ToolCallRequest,
};
use async_trait::async_trait;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub struct MockProvider {
    name: String,
    caps: ProviderCapabilities,
    responses: HashMap<String, String>,
    default_response: String,
    sequence: Option<(Vec<String>, Arc<AtomicUsize>)>,
    tool_call_response: Option<Vec<ToolCallRequest>>,
    tool_call_sequence: Option<(Vec<Vec<ToolCallRequest>>, Arc<AtomicUsize>)>,
    confidence: AnswerConfidence,
}

impl MockProvider {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            caps: ProviderCapabilities {
                max_context_tokens: 1_000_000,
                quality_tier: QualityTier::High,
                local: true,
                cost_per_1k_input_tokens: 0.0,
                cost_per_1k_output_tokens: 0.0,
                ..Default::default()
            },
            responses: HashMap::new(),
            default_response: "mock response".to_string(),
            sequence: None,
            tool_call_response: None,
            tool_call_sequence: None,
            confidence: AnswerConfidence::mock(0.85),
        }
    }

    /// Add a pattern match: if prompt contains `pattern`, return `response`
    pub fn with_response(mut self, pattern: &str, response: &str) -> Self {
        self.responses
            .insert(pattern.to_string(), response.to_string());
        self
    }

    pub fn with_default(mut self, response: &str) -> Self {
        self.default_response = response.to_string();
        self
    }

    /// Return responses in round-robin order from the given sequence.
    /// Takes priority over pattern-based and default responses.
    pub fn with_responses_sequence(mut self, responses: Vec<String>) -> Self {
        self.sequence = Some((responses, Arc::new(AtomicUsize::new(0))));
        self
    }

    /// Price this mock like a paid provider: `complete` then reports the
    /// configured per-1K-token cost instead of `0.0`, so cost-tracking paths
    /// (run, spawn, pool, send) are testable end to end without a real
    /// provider. `[providers.*.capabilities]` in the config reaches this
    /// through `build_provider` (#475). `None` keeps the current price.
    pub fn with_cost(mut self, per_1k_input: Option<f32>, per_1k_output: Option<f32>) -> Self {
        if let Some(cost) = per_1k_input {
            self.caps.cost_per_1k_input_tokens = cost;
        }
        if let Some(cost) = per_1k_output {
            self.caps.cost_per_1k_output_tokens = cost;
        }
        self
    }

    /// Simulate tool call responses from the LLM.
    pub fn with_tool_call_response(mut self, tool_calls: Vec<ToolCallRequest>) -> Self {
        self.tool_call_response = Some(tool_calls);
        self
    }

    /// Simulate multi-turn tool-use conversations.
    /// Each entry is the tool calls for that turn. After the sequence is
    /// exhausted, subsequent calls return no tool calls (draining, not cycling).
    pub fn with_tool_call_sequence(mut self, sequence: Vec<Vec<ToolCallRequest>>) -> Self {
        self.tool_call_sequence = Some((sequence, Arc::new(AtomicUsize::new(0))));
        self
    }

    /// Set the mock's answer confidence: a number (`0.7`) or `None` for
    /// unknown (#814). Default is 0.85, marked as mock.
    pub fn with_confidence(mut self, confidence: impl Into<Option<f32>>) -> Self {
        self.confidence = match confidence.into() {
            Some(value) => AnswerConfidence::mock(value),
            None => AnswerConfidence::unknown("mock confidence set to unknown"),
        };
        self
    }

    pub fn with_unknown_confidence(self) -> Self {
        self.with_confidence(None::<f32>)
    }
}

#[async_trait]
impl LLMProvider for MockProvider {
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
        let content = if let Some((ref seq, ref counter)) = self.sequence {
            let idx = counter.fetch_add(1, Ordering::Relaxed) % seq.len();
            seq[idx].clone()
        } else {
            self.responses
                .iter()
                .find(|(pattern, _)| req.prompt.contains(pattern.as_str()))
                .map(|(_, resp)| resp.clone())
                .unwrap_or_else(|| self.default_response.clone())
        };

        let tool_calls = if let Some((ref seq, ref counter)) = self.tool_call_sequence {
            let idx = counter.fetch_add(1, Ordering::Relaxed);
            if idx < seq.len() {
                seq[idx].clone()
            } else {
                Vec::new()
            }
        } else {
            self.tool_call_response.clone().unwrap_or_default()
        };

        let tokens_in = (req.prompt.len() / 4) as u32;
        let tokens_out = (content.len() / 4) as u32;
        let cost_usd = (tokens_in as f32 / 1000.0) * self.caps.cost_per_1k_input_tokens
            + (tokens_out as f32 / 1000.0) * self.caps.cost_per_1k_output_tokens;

        Ok(CompletionResponse {
            tokens_in,
            tokens_out,
            content,
            tool_calls,
            latency_ms: 1,
            model_used: "mock-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd,
            confidence: self.confidence.clone(),
        })
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

// ── Mock Embedding Provider ──────────────────────────────────────────────────

pub struct MockEmbeddingProvider {
    name: String,
    dimensions: usize,
}

impl MockEmbeddingProvider {
    pub fn new(name: &str, dimensions: usize) -> Self {
        Self {
            name: name.to_string(),
            dimensions,
        }
    }
}

#[async_trait]
impl EmbeddingProvider for MockEmbeddingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn embedding_dimensions(&self) -> usize {
        self.dimensions
    }

    fn cost_per_1k_tokens(&self) -> f32 {
        0.0
    }

    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        // Deterministic fake vectors: hash each text to produce a fixed-length f32 vector.
        // Similar texts won't produce similar vectors, but this is sufficient for testing
        // the pipeline (embed → store → search) without a real provider.
        let embeddings = request
            .texts
            .iter()
            .map(|text| {
                let mut vec = Vec::with_capacity(self.dimensions);
                for i in 0..self.dimensions {
                    let mut hasher = DefaultHasher::new();
                    text.hash(&mut hasher);
                    i.hash(&mut hasher);
                    let h = hasher.finish();
                    // Normalize to [-1.0, 1.0] range
                    vec.push(((h as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32);
                }
                // Normalize to unit vector for cosine similarity
                let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for x in &mut vec {
                        *x /= norm;
                    }
                }
                vec
            })
            .collect();

        let tokens_used = request.texts.iter().map(|t| t.len() as u32 / 4).sum();

        Ok(EmbeddingResponse {
            embeddings,
            model_used: "mock-embed".to_string(),
            tokens_used,
            cost_usd: 0.0,
        })
    }
}
