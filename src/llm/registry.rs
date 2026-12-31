use crate::config::ForgeConfig;
use crate::llm::cost_tracker::CostTracker;
use crate::llm::providers::{build_provider, mock};
use crate::llm::{
    AnswerConfidence, BoxedProvider, CapabilityHint, CompletionRequest, CompletionResponse,
    ConfidenceOrigin, LLMProvider, ProviderError,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

struct ProviderLogprobs {
    disabled: AtomicBool,
    probed: AtomicBool,
    first: tokio::sync::Mutex<()>,
}

impl Default for ProviderLogprobs {
    fn default() -> Self {
        Self {
            disabled: AtomicBool::new(false),
            probed: AtomicBool::new(false),
            first: tokio::sync::Mutex::new(()),
        }
    }
}

pub struct ProviderRegistry {
    providers: HashMap<String, BoxedProvider>,
    fallbacks: HashMap<String, String>,
    default: String,
    /// #606 — the recording being replayed names only the mock provider, so
    /// every call resolves to it whatever the hints or ambient config say.
    replay_all_mock: bool,
    /// Phase → ordered provider chain (#361). When a `CapabilityHint.phase`
    /// matches a key here, the chain is tried in order; on failure we fall
    /// through to the per-provider `fallbacks` link from the last attempted
    /// chain entry. Bare `reason`/`classify` calls (no phase) still resolve
    /// via the legacy quality-tier path.
    routing: HashMap<String, Vec<String>>,
    /// Per-provider logprobs state for the one retry without the field (#814).
    logprobs: Mutex<HashMap<String, Arc<ProviderLogprobs>>>,
    /// Providers whose unknown-confidence warning was already printed (#814).
    unknown_warned: Mutex<HashSet<String>>,
}

impl ProviderRegistry {
    pub fn from_config(mut config: ForgeConfig) -> Result<Self, ProviderError> {
        config.resolve_env_vars();
        // #503 — each `[llm.routing]` entry is a provider name or an ordered
        // primary+fallback chain. Startup validation of the names happens
        // below, once the providers exist.
        let routing = config
            .llm
            .routing
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|(phase, spec)| (phase, spec.providers()))
            .collect();
        let mut registry = Self {
            providers: HashMap::new(),
            fallbacks: HashMap::new(),
            default: config.llm.default.clone(),
            replay_all_mock: false,
            routing,
            logprobs: Mutex::new(HashMap::new()),
            unknown_warned: Mutex::new(HashSet::new()),
        };

        for (name, provider_config) in &config.providers {
            let provider =
                build_provider(name, provider_config).map_err(|e| ProviderError::Unavailable {
                    provider: name.clone(),
                    reason: e.to_string(),
                })?;
            registry.providers.insert(name.clone(), provider);

            if let Some(fb) = &provider_config.fallback {
                registry.fallbacks.insert(name.clone(), fb.clone());
            }
        }

        // #606 — a replay whose recording is all-mock resolves from the fixture
        // alone: select the mock provider instead of requiring configuration.
        // Config-provided providers stay, so a pinned mock keeps its entry.
        if crate::llm::fixtures::replay_is_all_mock()? {
            registry.replay_all_mock = true;
            registry
                .providers
                .entry(crate::llm::fixtures::MOCK_PROVIDER.to_string())
                .or_insert_with(|| {
                    Arc::new(mock::MockProvider::new(crate::llm::fixtures::MOCK_PROVIDER))
                        as BoxedProvider
                });
        }

        // #503 — every routing entry must name a provider that exists. This
        // is a startup error: a typo in `[llm.routing]` must never resolve to
        // the default or the mock provider later on (#453 contract).
        registry.validate_routing()?;

        if let Some(mode) = crate::llm::fixtures::mode() {
            registry.apply_fixture_mode(mode)?;
        }

        Ok(registry)
    }

    /// Replace every registered provider with its fixture recorder/replayer
    /// (#478). `from_config` calls this when a mode is set; tests call it
    /// directly so they never have to touch the process-global mode.
    pub fn apply_fixture_mode(
        &mut self,
        mode: &crate::llm::fixtures::FixtureMode,
    ) -> Result<(), ProviderError> {
        crate::llm::fixtures::wrap_providers(&mut self.providers, mode)
    }

    /// Manual builder for tests
    pub fn new(default: &str) -> Self {
        Self {
            providers: HashMap::new(),
            fallbacks: HashMap::new(),
            default: default.to_string(),
            replay_all_mock: false,
            routing: HashMap::new(),
            logprobs: Mutex::new(HashMap::new()),
            unknown_warned: Mutex::new(HashSet::new()),
        }
    }

    pub fn register(&mut self, name: &str, provider: BoxedProvider) {
        self.providers.insert(name.to_string(), provider);
    }

    pub fn set_fallback(&mut self, from: &str, to: &str) {
        self.fallbacks.insert(from.to_string(), to.to_string());
    }

    /// Replace the phase routing table. Built from `forge.config.toml`'s
    /// `[llm.routing]` (#503), keyed by phase name.
    pub fn set_routing(&mut self, table: HashMap<String, Vec<String>>) {
        self.routing = table;
    }

    /// #503 — reject a `[llm.routing]` table that could never serve a phase:
    /// an empty chain, or a name that no `[providers.*]` entry defines. Both
    /// are startup errors, so config-only typos fail loudly instead of
    /// silently falling back to the default provider.
    ///
    /// #509 — phases are visited in sorted order and every bad phase is
    /// reported, one line each, so the message is the same on every run
    /// instead of whichever entry `HashMap` happened to yield first.
    fn validate_routing(&self) -> Result<(), ProviderError> {
        let mut known: Vec<&str> = self.providers.keys().map(String::as_str).collect();
        known.sort_unstable();

        let mut phases: Vec<(&str, &Vec<String>)> = self
            .routing
            .iter()
            .map(|(phase, chain)| (phase.as_str(), chain))
            .collect();
        phases.sort_unstable_by_key(|(phase, _)| *phase);

        let mut problems = Vec::new();
        for (phase, chain) in phases {
            if chain.is_empty() {
                problems.push(format!(
                    "[llm.routing] phase '{}' has an empty provider chain; \
                     list at least one provider or remove the entry",
                    phase
                ));
            }
            for name in chain {
                if !self.providers.contains_key(name) {
                    problems.push(format!(
                        "[llm.routing] phase '{}' names unknown provider '{}'; known: {}; \
                         add it under [providers] or correct the name",
                        phase,
                        name,
                        known.join(", ")
                    ));
                }
            }
        }

        if problems.is_empty() {
            Ok(())
        } else {
            // #509 — a config typo is not a provider that is down: nothing was
            // called, and "provider '[llm.routing]' is unavailable" sent the
            // reader looking for an outage instead of at their own table.
            Err(ProviderError::InvalidConfig {
                reason: problems.join("\n"),
            })
        }
    }

    /// Set the chain for a single phase. Convenience for tests and granular
    /// updates without rebuilding the whole table.
    pub fn set_phase_chain(&mut self, phase: &str, chain: Vec<String>) {
        self.routing.insert(phase.to_string(), chain);
    }

    pub async fn resolve_and_complete(
        &self,
        request: CompletionRequest,
        hint: Option<&CapabilityHint>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.resolve_and_complete_admitted(request, hint, None)
            .await
    }

    /// Like [`resolve_and_complete`], with an admission hook checked
    /// immediately before every provider attempt in the chain and fallback
    /// walk. An exhausted tracker stops the chain before the next dispatch.
    pub async fn resolve_and_complete_admitted(
        &self,
        request: CompletionRequest,
        hint: Option<&CapabilityHint>,
        admission: Option<&CostTracker>,
    ) -> Result<CompletionResponse, ProviderError> {
        let chain = self.choose_chain(hint)?;
        self.try_chain(&chain, request, admission).await
    }

    /// Resolve the ordered provider chain for a hint:
    /// 1. Explicit `provider_name` pin always wins (single-element chain).
    /// 2. Phase-keyed chain from the routing table when `hint.phase` matches.
    /// 3. Capability-based `find_best` when other hint fields are set.
    /// 4. Default provider as a last resort.
    ///
    /// Unknown phase keys fall through to (4) — config-only typos shouldn't
    /// stop the runtime; the diagnostic surfaces in the warning logs.
    fn choose_chain(&self, hint: Option<&CapabilityHint>) -> Result<Vec<String>, ProviderError> {
        // #606 — every recorded call names the mock provider, so replay pins
        // resolution to it: a capability hint, phase chain or default from
        // ambient configuration cannot be served by the recording anyway.
        if self.replay_all_mock {
            return Ok(vec![crate::llm::fixtures::MOCK_PROVIDER.to_string()]);
        }
        match hint {
            Some(h) if h.provider_name.is_some() => {
                let name = h.provider_name.as_ref().unwrap();
                if self.providers.contains_key(name) {
                    Ok(vec![name.clone()])
                } else {
                    Err(ProviderError::NoSatisfyingProvider {
                        requirements: format!("explicitly requested '{}' but not configured", name),
                    })
                }
            }
            Some(h) if h.phase.is_some() => {
                let phase = h.phase.as_ref().unwrap();
                match self.routing.get(phase) {
                    Some(chain) if !chain.is_empty() => {
                        for name in chain {
                            if !self.providers.contains_key(name) {
                                return Err(ProviderError::NoSatisfyingProvider {
                                    requirements: format!(
                                        "phase '{}' chain references unknown provider '{}'",
                                        phase, name
                                    ),
                                });
                            }
                        }
                        Ok(chain.clone())
                    }
                    _ => {
                        eprintln!(
                            "[forge] phase '{}' has no routing entry; using default '{}'",
                            phase, self.default
                        );
                        Ok(vec![self.default.clone()])
                    }
                }
            }
            Some(h) => self.find_best(h).map(|name| vec![name]),
            None => Ok(vec![self.default.clone()]),
        }
    }

    /// Every provider name a call with `hint` can reach, in call order: the
    /// chosen default/phase/capability chain plus each entry's per-provider
    /// fallback chain. Deduplicated so fallback cycles cannot loop. Empty when
    /// no provider satisfies the hint (the call itself reports that error).
    pub fn reachable_providers(&self, hint: Option<&CapabilityHint>) -> Vec<String> {
        let Ok(chain) = self.choose_chain(hint) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for start in chain {
            let mut current = Some(start);
            while let Some(name) = current {
                if out.contains(&name) {
                    break;
                }
                out.push(name.clone());
                current = self.fallbacks.get(&name).cloned();
            }
        }
        out
    }

    /// Walk the chain in order; for each entry, delegate to the per-provider
    /// `fallbacks` linked-list. The chain composes with per-provider fallback:
    /// each chain step is "try this provider with its own fallback", and we
    /// only advance to the next chain step after that nested chain is fully
    /// exhausted. This keeps existing per-provider `fallback` config working
    /// untouched while letting clone-dev declare richer per-phase chains.
    async fn try_chain(
        &self,
        chain: &[String],
        request: CompletionRequest,
        admission: Option<&CostTracker>,
    ) -> Result<CompletionResponse, ProviderError> {
        let mut last_err: Option<ProviderError> = None;
        for (idx, name) in chain.iter().enumerate() {
            match self
                .try_with_fallback(name, request.clone(), admission)
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(e @ ProviderError::Budget(_)) => return Err(e),
                Err(e) => {
                    if idx + 1 < chain.len() {
                        eprintln!(
                            "[forge] chain step {}/{} ('{}') failed: {}. Advancing chain.",
                            idx + 1,
                            chain.len(),
                            name,
                            e
                        );
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(
            last_err.unwrap_or_else(|| ProviderError::NoSatisfyingProvider {
                requirements: "empty provider chain".to_string(),
            }),
        )
    }

    fn find_best(&self, hint: &CapabilityHint) -> Result<String, ProviderError> {
        let mut candidates: Vec<(&String, &BoxedProvider)> = self
            .providers
            .iter()
            .filter(|(_, p)| self.satisfies(p.as_ref(), hint))
            .collect();

        if candidates.is_empty() {
            return Err(ProviderError::NoSatisfyingProvider {
                requirements: format!("{:?}", hint),
            });
        }

        candidates.sort_by(|(_, a), (_, b)| {
            let cost_a = a.capabilities().cost_per_1k_input_tokens;
            let cost_b = b.capabilities().cost_per_1k_input_tokens;
            cost_a.partial_cmp(&cost_b).unwrap()
        });

        Ok(candidates[0].0.clone())
    }

    fn satisfies(&self, provider: &dyn LLMProvider, hint: &CapabilityHint) -> bool {
        let caps = provider.capabilities();

        if hint.local_only && !caps.local {
            return false;
        }

        if let Some(min_ctx) = hint.min_context_tokens {
            if caps.max_context_tokens < min_ctx {
                return false;
            }
        }

        if let Some(required) = &hint.quality {
            if caps.quality_tier < *required {
                return false;
            }
        }

        true
    }

    async fn try_with_fallback(
        &self,
        start_name: &str,
        request: CompletionRequest,
        admission: Option<&CostTracker>,
    ) -> Result<CompletionResponse, ProviderError> {
        let mut current_name = start_name.to_string();

        loop {
            if let Some(tracker) = admission {
                tracker.check_exhausted()?;
            }
            let provider = self.providers.get(&current_name).cloned().ok_or_else(|| {
                ProviderError::Unavailable {
                    provider: current_name.clone(),
                    reason: "not found in registry".to_string(),
                }
            })?;

            match self
                .complete_with_logprobs(&current_name, &provider, &request, admission)
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    eprintln!(
                        "[forge] provider '{}' failed: {}. {}",
                        current_name,
                        e,
                        self.fallbacks
                            .get(&current_name)
                            .map(|f| format!("Trying fallback '{}'.", f))
                            .unwrap_or_else(|| "No fallback configured.".to_string())
                    );

                    match self.fallbacks.get(&current_name) {
                        Some(fallback) => current_name = fallback.clone(),
                        None => return Err(e),
                    }
                }
            }
        }
    }

    fn logprobs_state(&self, name: &str) -> Arc<ProviderLogprobs> {
        let mut states = self.logprobs.lock().expect("logprobs state poisoned");
        states
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(ProviderLogprobs::default()))
            .clone()
    }

    /// Run one provider attempt, asking for logprobs when allowed. The first
    /// probe per provider is serialized so parallel first requests cannot all
    /// repeat the refusal. If the refusal names `logprobs`, the registry
    /// repeats once without the field after a fresh budget admission and
    /// leaves it out for this provider for the rest of the run (#814).
    async fn complete_with_logprobs(
        &self,
        name: &str,
        provider: &BoxedProvider,
        request: &CompletionRequest,
        admission: Option<&CostTracker>,
    ) -> Result<CompletionResponse, ProviderError> {
        let state = self.logprobs_state(name);
        let wants = request.logprobs && request.tools.is_empty() && provider.logprobs_enabled();
        let mut guard = None;
        if wants && !state.disabled.load(Ordering::Acquire) && !state.probed.load(Ordering::Acquire)
        {
            let first = state.first.lock().await;
            if !state.probed.load(Ordering::Acquire) {
                guard = Some(first);
            }
        }
        let use_logprobs = wants && !state.disabled.load(Ordering::Acquire);
        let mut attempt = request.clone();
        attempt.logprobs = use_logprobs;
        let first = guard.is_some();
        let result = provider.complete(attempt).await;
        if first {
            state.probed.store(true, Ordering::Release);
        }
        match result {
            Ok(resp) => {
                drop(guard);
                Ok(resp)
            }
            Err(error) => {
                let names_logprobs = error.to_string().to_ascii_lowercase().contains("logprobs");
                if use_logprobs && names_logprobs {
                    state.disabled.store(true, Ordering::Release);
                    if let Some(tracker) = admission {
                        tracker.check_exhausted()?;
                    }
                    let mut retry = request.clone();
                    retry.logprobs = false;
                    let retried = provider.complete(retry).await;
                    drop(guard);
                    retried
                } else {
                    drop(guard);
                    if use_logprobs {
                        Err(add_logprobs_hint(error))
                    } else {
                        Err(error)
                    }
                }
            }
        }
    }

    /// Print one stderr line per provider and run when an answer has unknown
    /// confidence and no `assumed_confidence` filled it (#814). Not for mock
    /// providers and not with JSON output.
    pub fn warn_unknown_confidence(&self, provider: &str, confidence: &AnswerConfidence) {
        if confidence.value.is_some()
            || !matches!(confidence.origin, ConfidenceOrigin::Unknown { .. })
            || provider == crate::llm::fixtures::MOCK_PROVIDER
            || json_output()
        {
            return;
        }
        let mut warned = self
            .unknown_warned
            .lock()
            .expect("unknown warning state poisoned");
        if !warned.insert(provider.to_string()) {
            return;
        }
        let reason = confidence
            .origin
            .reason()
            .unwrap_or("no token probabilities");
        eprintln!(
            "[forge] provider '{}' returned an unknown confidence: {}; use `else`, set assumed_confidence in [providers.{}], or use a pool",
            provider, reason, provider
        );
    }

    pub fn get(&self, name: &str) -> Option<&BoxedProvider> {
        self.providers.get(name)
    }

    pub async fn health_check_all(&self) -> HashMap<String, Result<(), ProviderError>> {
        let mut results = HashMap::new();
        for (name, provider) in &self.providers {
            results.insert(name.clone(), provider.health_check().await);
        }
        results
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.providers.keys().map(|s| s.as_str()).collect()
    }
}

fn add_logprobs_hint(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::Rejected { provider, reason } => ProviderError::Rejected {
            reason: format!(
                "{} (hint: set `logprobs = false` under [providers.{}] if this endpoint does not support token probabilities)",
                reason, provider
            ),
            provider,
        },
        other => other,
    }
}

fn json_output() -> bool {
    std::env::args().any(|arg| arg == "--json")
        || std::env::var("FORGE_OUTPUT")
            .map(|value| value == "json")
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::mock::MockProvider;
    use crate::llm::{ProviderCapabilities, QualityTier};
    use std::sync::Arc;

    /// A provider that always fails — used to test fallback chains
    struct FailingProvider {
        name: String,
        caps: ProviderCapabilities,
    }

    impl FailingProvider {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
                caps: ProviderCapabilities::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LLMProvider for FailingProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }

        async fn complete(
            &self,
            _req: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            Err(ProviderError::Unavailable {
                provider: self.name.clone(),
                reason: "always fails".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn default_provider_selected() {
        let mock = MockProvider::new("default").with_default("hello");
        let mut registry = ProviderRegistry::new("default");
        registry.register("default", Arc::new(mock));

        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("test"), None)
            .await
            .unwrap();
        assert_eq!(resp.content, "hello");
        assert_eq!(resp.provider_name, "default");
    }

    #[tokio::test]
    async fn fallback_on_failure() {
        let primary = FailingProvider::new("primary");
        let fallback = MockProvider::new("fallback").with_default("fallback response");

        let mut registry = ProviderRegistry::new("primary");
        registry.register("primary", Arc::new(primary));
        registry.register("fallback", Arc::new(fallback));
        registry.set_fallback("primary", "fallback");

        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("test"), None)
            .await
            .unwrap();
        assert_eq!(resp.content, "fallback response");
        assert_eq!(resp.provider_name, "fallback");
    }

    #[tokio::test]
    async fn explicit_provider_pin() {
        let mock = MockProvider::new("pinned").with_default("pinned response");
        let mut registry = ProviderRegistry::new("other");
        registry.register("pinned", Arc::new(mock));

        let hint = CapabilityHint {
            provider_name: Some("pinned".to_string()),
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("test"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "pinned");
    }

    #[tokio::test]
    async fn local_only_routing() {
        // Cloud provider (not local)
        struct CloudProvider(ProviderCapabilities);
        #[async_trait::async_trait]
        impl LLMProvider for CloudProvider {
            fn name(&self) -> &str {
                "cloud"
            }
            fn capabilities(&self) -> &ProviderCapabilities {
                &self.0
            }
            async fn complete(
                &self,
                _req: CompletionRequest,
            ) -> Result<CompletionResponse, ProviderError> {
                Ok(CompletionResponse {
                    content: "cloud".to_string(),
                    tool_calls: vec![],
                    tokens_in: 1,
                    tokens_out: 1,
                    latency_ms: 1,
                    model_used: "cloud".to_string(),
                    provider_name: "cloud".to_string(),
                    cost_usd: 0.01,
                    confidence: AnswerConfidence::unknown("test"),
                })
            }
        }

        let cloud = CloudProvider(ProviderCapabilities {
            local: false,
            cost_per_1k_input_tokens: 0.01,
            ..Default::default()
        });
        let local = MockProvider::new("local").with_default("local response");

        let mut registry = ProviderRegistry::new("cloud");
        registry.register("cloud", Arc::new(cloud));
        registry.register("local", Arc::new(local));

        let hint = CapabilityHint {
            local_only: true,
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("test"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "local");
    }

    #[tokio::test]
    async fn no_satisfying_provider_error() {
        let mock = MockProvider::new("mock");
        let mut registry = ProviderRegistry::new("mock");
        registry.register("mock", Arc::new(mock));

        let hint = CapabilityHint {
            quality: Some(QualityTier::High),
            min_context_tokens: Some(999_999_999),
            ..Default::default()
        };
        let result = registry
            .resolve_and_complete(CompletionRequest::simple("test"), Some(&hint))
            .await;
        assert!(matches!(
            result,
            Err(ProviderError::NoSatisfyingProvider { .. })
        ));
    }

    // ── #361 — phase-keyed routing ─────────────────────────────────────

    #[tokio::test]
    async fn phase_routing_dispatches_to_configured_provider() {
        let sonnet = MockProvider::new("sonnet").with_default("from sonnet");
        let gpt4o = MockProvider::new("gpt-4o").with_default("from gpt-4o");
        let ollama = MockProvider::new("ollama").with_default("from ollama");

        let mut registry = ProviderRegistry::new("sonnet");
        registry.register("sonnet", Arc::new(sonnet));
        registry.register("gpt-4o", Arc::new(gpt4o));
        registry.register("ollama", Arc::new(ollama));
        registry.set_phase_chain("plan", vec!["sonnet".into()]);
        registry.set_phase_chain("implement", vec!["gpt-4o".into()]);
        registry.set_phase_chain("ops_investigate", vec!["ollama".into()]);

        let plan = CapabilityHint {
            phase: Some("plan".into()),
            ..Default::default()
        };
        let imp = CapabilityHint {
            phase: Some("implement".into()),
            ..Default::default()
        };
        let ops = CapabilityHint {
            phase: Some("ops_investigate".into()),
            ..Default::default()
        };

        let plan_resp = registry
            .resolve_and_complete(CompletionRequest::simple("p"), Some(&plan))
            .await
            .unwrap();
        let imp_resp = registry
            .resolve_and_complete(CompletionRequest::simple("i"), Some(&imp))
            .await
            .unwrap();
        let ops_resp = registry
            .resolve_and_complete(CompletionRequest::simple("o"), Some(&ops))
            .await
            .unwrap();

        assert_eq!(plan_resp.provider_name, "sonnet");
        assert_eq!(imp_resp.provider_name, "gpt-4o");
        assert_eq!(ops_resp.provider_name, "ollama");
    }

    #[tokio::test]
    async fn phase_routing_walks_chain_on_failure() {
        // Primary fails; chain advances to the next entry. Cost is charged
        // to whichever provider actually served (#361 DoD).
        let primary = FailingProvider::new("primary");
        let secondary = FailingProvider::new("secondary");
        let tertiary = MockProvider::new("tertiary").with_default("served");

        let mut registry = ProviderRegistry::new("tertiary");
        registry.register("primary", Arc::new(primary));
        registry.register("secondary", Arc::new(secondary));
        registry.register("tertiary", Arc::new(tertiary));
        registry.set_phase_chain(
            "plan",
            vec!["primary".into(), "secondary".into(), "tertiary".into()],
        );

        let hint = CapabilityHint {
            phase: Some("plan".into()),
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("test"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "tertiary");
        assert_eq!(resp.content, "served");
    }

    #[tokio::test]
    async fn unknown_phase_falls_back_to_default() {
        let default_p = MockProvider::new("default-p").with_default("default served");
        let mut registry = ProviderRegistry::new("default-p");
        registry.register("default-p", Arc::new(default_p));
        // No routing configured.

        let hint = CapabilityHint {
            phase: Some("does_not_exist".into()),
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("x"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "default-p");
    }

    #[tokio::test]
    async fn phase_chain_referencing_unknown_provider_errors() {
        let mock = MockProvider::new("real");
        let mut registry = ProviderRegistry::new("real");
        registry.register("real", Arc::new(mock));
        // Chain references a provider that was never registered.
        registry.set_phase_chain("plan", vec!["ghost".into()]);

        let hint = CapabilityHint {
            phase: Some("plan".into()),
            ..Default::default()
        };
        let result = registry
            .resolve_and_complete(CompletionRequest::simple("x"), Some(&hint))
            .await;
        assert!(matches!(
            result,
            Err(ProviderError::NoSatisfyingProvider { .. })
        ));
    }

    // ── #503 — [llm.routing] provider chains from config ───────────────

    #[tokio::test]
    async fn config_chain_advances_to_second_provider() {
        // The chain declared in `[llm.routing]` is what drives resolution:
        // when the first provider fails, the second answers.
        let toml = r#"
[llm]
default = "primary"

[llm.routing]
plan = ["primary", "secondary"]

[providers.primary]
type = "mock"

[providers.secondary]
type = "mock"
"#;
        let config: crate::config::ForgeConfig = toml::from_str(toml).expect("config parse");
        // The chain is baked into the registry at build time.
        let mut registry = ProviderRegistry::from_config(config).expect("registry build");

        // Swap the config-built mocks: primary always fails, secondary answers.
        registry.register("primary", Arc::new(FailingProvider::new("primary")));
        registry.register(
            "secondary",
            Arc::new(MockProvider::new("secondary").with_default("served")),
        );

        let hint = CapabilityHint {
            phase: Some("plan".into()),
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("x"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "secondary");
        assert_eq!(resp.content, "served");
    }

    #[test]
    fn config_chain_with_unknown_provider_is_startup_error() {
        let toml = r#"
[llm]
default = "mock"

[llm.routing]
plan = ["mock", "ghost"]

[providers.mock]
type = "mock"
"#;
        let config: crate::config::ForgeConfig = toml::from_str(toml).expect("config parse");
        let err = match ProviderRegistry::from_config(config) {
            Ok(_) => panic!("unknown provider in a chain must fail at startup"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("[llm.routing] phase 'plan' names unknown provider 'ghost'"),
            "{err}"
        );
        assert!(err.contains("known: mock"), "{err}");
        // The DoD asks for a next step, not just a diagnosis.
        assert!(err.contains("[providers]"), "{err}");
    }

    #[test]
    fn config_empty_chain_is_startup_error() {
        let toml = r#"
[llm]
default = "mock"

[llm.routing]
plan = []

[providers.mock]
type = "mock"
"#;
        let config: crate::config::ForgeConfig = toml::from_str(toml).expect("config parse");
        let err = match ProviderRegistry::from_config(config) {
            Ok(_) => panic!("empty chain must fail at startup"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("phase 'plan' has an empty provider chain"),
            "{err}"
        );
    }

    #[test]
    fn config_reports_every_invalid_phase_in_sorted_order() {
        // #509 — HashMap order must not decide which typo the user sees.
        let toml = r#"
[llm]
default = "mock"

[llm.routing]
plan = ["mock", "ghost-b"]
implement = []
design = ["ghost-a"]

[providers.mock]
type = "mock"
"#;
        let config: crate::config::ForgeConfig = toml::from_str(toml).expect("config parse");
        let err = match ProviderRegistry::from_config(config) {
            Ok(_) => panic!("invalid phases must fail at startup"),
            Err(e) => e.to_string(),
        };
        // A config typo is not an outage (#509).
        assert!(err.starts_with("invalid [llm] configuration:"), "{err}");
        assert!(!err.contains("unavailable"), "{err}");
        let lines: Vec<&str> = err
            .lines()
            .filter(|line| line.contains("[llm.routing]"))
            .collect();
        assert_eq!(lines.len(), 3, "{err}");
        assert!(lines[0].contains("phase 'design'"), "{err}");
        assert!(lines[0].contains("unknown provider 'ghost-a'"), "{err}");
        assert!(lines[1].contains("phase 'implement'"), "{err}");
        assert!(lines[1].contains("has an empty provider chain"), "{err}");
        assert!(lines[2].contains("phase 'plan'"), "{err}");
        assert!(lines[2].contains("unknown provider 'ghost-b'"), "{err}");
    }

    #[tokio::test]
    async fn explicit_provider_pin_wins_over_phase() {
        // hint.provider_name set together with hint.phase: pin still wins.
        // Lets agent code force a specific provider for one call without
        // touching config.
        let pinned = MockProvider::new("pinned").with_default("from pinned");
        let phase_target = MockProvider::new("phase-target").with_default("phase response");

        let mut registry = ProviderRegistry::new("phase-target");
        registry.register("pinned", Arc::new(pinned));
        registry.register("phase-target", Arc::new(phase_target));
        registry.set_phase_chain("plan", vec!["phase-target".into()]);

        let hint = CapabilityHint {
            phase: Some("plan".into()),
            provider_name: Some("pinned".into()),
            ..Default::default()
        };
        let resp = registry
            .resolve_and_complete(CompletionRequest::simple("x"), Some(&hint))
            .await
            .unwrap();
        assert_eq!(resp.provider_name, "pinned");
    }

    #[tokio::test]
    async fn apply_fixture_mode_replaces_every_provider() {
        // #478 — the wrapping runs over the whole provider map, so a phase
        // chain or a fallback cannot dodge the recorder/replayer.
        use crate::llm::fixtures::FixtureMode;

        let toml = r#"
[llm]
default = "mock"

[providers.mock]
type = "mock"

[providers.alt]
type = "mock"
"#;
        let config: crate::config::ForgeConfig = toml::from_str(toml).expect("config parse");
        let path =
            std::env::temp_dir().join(format!("forge-478-{}.fixtures.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut recording = ProviderRegistry::from_config(config.clone()).expect("registry build");
        recording
            .apply_fixture_mode(&FixtureMode::Record(path.clone()))
            .expect("record mode");
        let live_default = recording
            .resolve_and_complete(
                CompletionRequest::simple("a prompt long enough to bill"),
                None,
            )
            .await
            .expect("live default call");
        let live_alt = recording
            .get("alt")
            .expect("alt registered")
            .complete(CompletionRequest::simple("a prompt long enough to bill"))
            .await
            .expect("live alt call");
        assert!(live_default.tokens_in > 0, "control: the live call billed");

        let mut replaying = ProviderRegistry::from_config(config).expect("registry build");
        assert_eq!(replaying.provider_names().len(), 2);
        replaying
            .apply_fixture_mode(&FixtureMode::Replay(path.clone()))
            .expect("replay mode");
        let replayed_default = replaying
            .resolve_and_complete(
                CompletionRequest::simple("a prompt long enough to bill"),
                None,
            )
            .await
            .expect("replayed default call");
        let replayed_alt = replaying
            .get("alt")
            .expect("alt registered")
            .complete(CompletionRequest::simple("a prompt long enough to bill"))
            .await
            .expect("replayed alt call");

        assert_eq!(replayed_default.content, live_default.content);
        assert_eq!(replayed_alt.content, live_alt.content);
        assert_eq!(replayed_default.tokens_in, 0);
        assert_eq!(replayed_alt.tokens_in, 0);
        let _ = std::fs::remove_file(&path);
    }
}
