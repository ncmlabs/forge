use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Deserialize, Clone)]
pub struct ForgeConfig {
    pub llm: LLMConfig,
    pub providers: HashMap<String, ProviderConfig>,
    pub server: Option<ServerConfig>,
    pub system: Option<SystemConfig>,
    pub web: Option<WebConfig>,
    pub exec: Option<ExecConfig>,
    pub skills: Option<SkillsConfig>,
    pub embeddings: Option<EmbeddingsConfig>,
    pub storage: Option<StorageConfig>,
}

/// Configuration for the unified persistent storage root (issue #253).
///
/// When set, all redb databases (agent memory, server state) open under
/// `<root>/*.redb`. Resolved via precedence in `ForgeStorage::resolve_root`.
#[derive(Debug, Deserialize, Clone)]
pub struct StorageConfig {
    pub root: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub cors_origins: Option<Vec<String>>,
    /// #485 — static file serving left core in v0.3. The table is still
    /// deserialized so [`ForgeConfig::validate`] can reject it with a pointer
    /// instead of silently ignoring it.
    #[serde(rename = "static")]
    pub removed_static: Option<toml::Value>,
    /// HMAC secrets for webhook signature verification, keyed by endpoint name.
    /// Example: `webhook_secrets = { github_push = "my-secret" }`
    pub webhook_secrets: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SystemConfig {
    pub max_agents: Option<usize>,
    pub max_memory_mb: Option<usize>,
    /// Per-agent event inbox capacity (#607). Positive integer; default 64.
    #[serde(default, deserialize_with = "deserialize_inbox_capacity")]
    pub inbox_capacity: Option<usize>,
}

impl SystemConfig {
    pub fn inbox_capacity_or_default(&self) -> usize {
        self.inbox_capacity
            .unwrap_or(crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY)
    }
}

fn deserialize_inbox_capacity<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    const MAX: usize = tokio::sync::Semaphore::MAX_PERMITS;
    let invalid = |value: &dyn std::fmt::Display| {
        serde::de::Error::custom(format!(
            "[system] inbox_capacity must be an integer between 1 and {MAX} (got {value})"
        ))
    };
    let value = <Option<toml::Value> as serde::Deserialize>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(toml::Value::Integer(n)) => usize::try_from(n)
            .ok()
            .filter(|n| (1..=MAX).contains(n))
            .map(Some)
            .ok_or_else(|| invalid(&n)),
        Some(other) => Err(invalid(&other)),
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct WebConfig {
    pub timeout_secs: Option<u64>,
    pub max_redirects: Option<usize>,
    pub search_provider: Option<String>,
    pub search_api_key: Option<String>,
    pub search_url: Option<String>,
}

impl WebConfig {
    pub fn timeout_or_default(&self) -> u64 {
        self.timeout_secs.unwrap_or(30)
    }

    pub fn max_redirects_or_default(&self) -> usize {
        self.max_redirects.unwrap_or(10)
    }
}

impl ServerConfig {
    pub fn host_or_default(&self) -> &str {
        self.host.as_deref().unwrap_or("127.0.0.1")
    }

    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or(3000)
    }
}

/// Configuration for the `exec` primitive (CLI execution).
#[derive(Debug, Deserialize, Clone)]
pub struct ExecConfig {
    pub default_timeout: Option<u64>,
    pub default_dir: Option<String>,
    pub allowed_commands: Option<Vec<String>>,
    pub denied_commands: Option<Vec<String>>,
    pub max_output_bytes: Option<usize>,
}

impl ExecConfig {
    pub fn timeout_or_default(&self) -> u64 {
        self.default_timeout.unwrap_or(30)
    }
}

/// Configuration for the skill bridge (SKILL.md loading and execution).
#[derive(Debug, Deserialize, Clone)]
pub struct SkillsConfig {
    pub skill_dirs: Option<Vec<String>>,
    pub timeout_secs: Option<u64>,
    pub max_turns: Option<usize>,
}

impl SkillsConfig {
    pub fn timeout_or_default(&self) -> u64 {
        self.timeout_secs.unwrap_or(30)
    }

    pub fn max_turns_or_default(&self) -> usize {
        self.max_turns.unwrap_or(10)
    }

    pub fn skill_dirs_or_default(&self) -> Vec<std::path::PathBuf> {
        self.skill_dirs
            .as_ref()
            .map(|dirs| dirs.iter().map(std::path::PathBuf::from).collect())
            .unwrap_or_else(|| {
                let mut defaults = vec![std::path::PathBuf::from("./skills")];
                if let Some(home) = dirs::home_dir() {
                    defaults.push(home.join(".forge/skills"));
                }
                defaults
            })
    }
}

/// Configuration for vector embeddings (issue #50).
/// References an existing [providers.*] entry for base_url and api_key.
#[derive(Debug, Deserialize, Clone)]
pub struct EmbeddingsConfig {
    /// Name of the provider from [providers.*] to use for embeddings.
    pub provider: String,
    /// Embedding model name (overrides the provider's chat model).
    pub model: Option<String>,
    /// Embedding vector dimensions (auto-detected if not set).
    pub dimensions: Option<usize>,
    /// Cost per 1K input tokens for embedding calls.
    pub cost_per_1k_tokens: Option<f32>,
}

/// One `[llm.routing]` entry (#503): either a single provider name — the
/// pre-#503 form, `plan = "deepseek"` — or an ordered chain,
/// `plan = ["deepseek", "glm"]`, tried primary-first.
///
/// Converted from a `toml::Value` by hand (#509): the previous `untagged`
/// derive rejected anything else with "data did not match any variant of
/// untagged enum RouteSpec" — an internal type name with no next step.
#[derive(Debug, Deserialize, Clone)]
#[serde(try_from = "toml::Value")]
pub enum RouteSpec {
    One(String),
    Chain(Vec<String>),
}

impl TryFrom<toml::Value> for RouteSpec {
    type Error = String;

    fn try_from(value: toml::Value) -> Result<Self, Self::Error> {
        match value {
            toml::Value::String(name) => Ok(RouteSpec::One(name)),
            toml::Value::Array(items) => {
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        toml::Value::String(name) => names.push(name),
                        other => {
                            let found = format!("array of {}", other.type_str());
                            return Err(route_value_error(&found));
                        }
                    }
                }
                Ok(RouteSpec::Chain(names))
            }
            other => Err(route_value_error(other.type_str())),
        }
    }
}

/// #509 — the single phrasing for every rejected `[llm.routing]` value.
fn route_value_error(found: &str) -> String {
    format!("must be a provider name or a list of provider names (got {found})")
}

impl RouteSpec {
    /// Providers to try, in order. Empty chains are rejected at registry
    /// startup (`ProviderRegistry::from_config`), which owns the startup
    /// error type.
    pub fn providers(&self) -> Vec<String> {
        match self {
            RouteSpec::One(name) => vec![name.clone()],
            RouteSpec::Chain(chain) => chain.clone(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct LLMConfig {
    pub default: String,
    #[serde(default, deserialize_with = "deserialize_routing")]
    pub routing: Option<HashMap<String, RouteSpec>>,
    pub budget: Option<BudgetConfig>,
}

/// #509 — deserialize `[llm.routing]` entry by entry so a value of the wrong
/// shape names its phase. toml's span lands on the `[llm.routing]` table
/// header, not on the offending `plan = 7` line, so the phase name is
/// prepended here instead of being read off the parser's snippet.
fn deserialize_routing<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, RouteSpec>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct RoutingVisitor;

    impl<'de> serde::de::Visitor<'de> for RoutingVisitor {
        type Value = HashMap<String, RouteSpec>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a table of phase = provider name or [provider names]")
        }

        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut routing = HashMap::new();
            while let Some(phase) = map.next_key::<String>()? {
                let value = map.next_value::<toml::Value>()?;
                let spec = RouteSpec::try_from(value).map_err(|e| {
                    serde::de::Error::custom(format!("[llm.routing] phase '{phase}' {e}"))
                })?;
                routing.insert(phase, spec);
            }
            Ok(routing)
        }
    }

    deserializer.deserialize_map(RoutingVisitor).map(Some)
}

#[derive(Debug, Deserialize, Clone)]
pub struct BudgetConfig {
    pub max_cost_usd: Option<f32>,
    pub max_total_tokens: Option<u32>,
    pub alert_at_pct: Option<u32>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ProviderConfig {
    #[serde(rename = "type")]
    pub type_: String,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub fallback: Option<String>,
    pub capabilities: Option<CapabilityOverride>,
    pub headers: Option<HashMap<String, String>>,
    pub timeout_secs: Option<u64>,
    /// Ask an OpenAI-compatible provider for token probabilities (#814).
    /// `None` asks by default; `false` leaves the field out.
    pub logprobs: Option<bool>,
    /// Number used only for answers of this provider whose confidence is
    /// unknown (#814). Never replaces a measured value.
    pub assumed_confidence: Option<f32>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct CapabilityOverride {
    pub max_context_tokens: Option<u32>,
    pub quality_tier: Option<crate::llm::QualityTier>,
    pub local: Option<bool>,
    pub cost_per_1k_input: Option<f32>,
    pub cost_per_1k_output: Option<f32>,
}

impl ForgeConfig {
    /// Whether mock was explicitly selected by `FORGE_MOCK=1` or
    /// `FORGE_PROVIDER=mock` (#447).
    fn explicit_mock_selected() -> bool {
        std::env::var("FORGE_MOCK")
            .map(|v| v == "1")
            .unwrap_or(false)
            || std::env::var("FORGE_PROVIDER")
                .map(|v| v == "mock")
                .unwrap_or(false)
    }

    /// Startup configuration resolution for compiled binaries: use a
    /// discoverable disk config, otherwise the embedded TOML, then apply the
    /// environment overrides exactly once to that chosen config. Validation
    /// errors propagate instead of silently falling back to mock.
    pub fn resolve_for_binary(embedded: Option<&str>) -> Result<Self, ConfigError> {
        if let Some(path) = Self::resolve_path()? {
            let config = Self::load(&path)?;
            return Self::apply_env_overrides(config);
        }
        if let Some(toml_str) = embedded {
            let config = Self::from_toml_str(toml_str)?;
            return Self::apply_env_overrides(config);
        }
        eprintln!("warning: no configuration found; falling back to mock provider config");
        Self::apply_env_overrides(Self::default_mock_config())
    }

    /// Build the run's shared cost tracker from the validated `[llm.budget]`
    /// section (after `FORGE_BUDGET` overrides). No configured limit keeps the
    /// tracker unlimited, matching the pre-#602 behaviour.
    pub fn cost_tracker(&self) -> crate::llm::cost_tracker::CostTracker {
        match self.llm.budget.as_ref() {
            Some(budget) => crate::llm::cost_tracker::CostTracker::new(
                budget.max_cost_usd,
                budget.alert_at_pct.unwrap_or(100),
            ),
            None => crate::llm::cost_tracker::CostTracker::new(None, 100),
        }
    }

    /// Per-agent event inbox capacity from `[system] inbox_capacity`.
    pub fn inbox_capacity(&self) -> usize {
        self.system
            .as_ref()
            .map(SystemConfig::inbox_capacity_or_default)
            .unwrap_or(crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY)
    }

    /// Parse a ForgeConfig from a TOML string (used by embedded configs in built binaries).
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let config: ForgeConfig =
            toml::from_str(s).map_err(|e| ConfigError::ParseError(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::FileNotFound(path.display().to_string(), e.to_string()))?;
        let invalid = |source: ConfigError| match source {
            // Keep the #485 removal message verbatim; its CLI contract test
            // asserts the exact text even when the config came from FORGE_CONFIG.
            ConfigError::StaticRemoved => ConfigError::StaticRemoved,
            other => ConfigError::InvalidConfig {
                path: path.display().to_string(),
                source: Box::new(other),
            },
        };
        let config: ForgeConfig = toml::from_str(&content)
            .map_err(|e| invalid(ConfigError::ParseError(e.to_string())))?;
        config.validate().map_err(invalid)?;
        Ok(config)
    }

    /// Resolve the config file path that would be used by
    /// `try_load_or_default` / `load_or_default`.
    pub fn resolve_path() -> Result<Option<std::path::PathBuf>, ConfigError> {
        // 1. Explicit override
        if let Some(path) = std::env::var_os("FORGE_CONFIG") {
            let p = std::path::PathBuf::from(path);
            if p.exists() {
                return Ok(Some(p));
            }
            if !Self::explicit_mock_selected() {
                return Err(ConfigError::FileNotFound(
                    p.display().to_string(),
                    "FORGE_* config override points to a missing file".to_string(),
                ));
            }
        }
        // 2. App-specific config (set by wrapper scripts for installed apps)
        if let Ok(path) = std::env::var("FORGE_APP_CONFIG") {
            let p = std::path::PathBuf::from(path);
            if p.exists() {
                return Ok(Some(p));
            }
        }
        // 3. Local config, then home config
        let search_paths = [
            Some(std::path::PathBuf::from("forge.config.toml")),
            dirs::home_dir().map(|d| d.join(".forge/config.toml")),
        ];
        for path in search_paths.iter().flatten() {
            if path.exists() {
                return Ok(Some(path.clone()));
            }
        }
        Ok(None)
    }

    /// Load config with the #447 no-silent-fallback contract:
    ///
    /// - A resolvable config file (env override / cwd / ~/.forge) always
    ///   wins and is returned as-is.
    /// - A config file that exists but fails to parse/load is a hard error —
    ///   a broken production config must never degrade to mock.
    /// - No config file at all falls back to mock **only when mock is
    ///   explicitly selected** (`FORGE_MOCK=1` or `FORGE_PROVIDER=mock`);
    ///   otherwise it is a hard error naming the searched paths, so a
    ///   broken launch can never print `mock response` and look like a
    ///   successful real-provider run.
    pub fn try_load_or_default() -> Result<Self, ConfigError> {
        let explicit_mock = Self::explicit_mock_selected();

        // 1. Explicit env-override config path. Only FORGE_CONFIG accepts
        // non-Unicode values; FORGE_APP_CONFIG keeps the existing lookup.
        let override_path = match std::env::var_os("FORGE_CONFIG") {
            Some(path) => Some(std::path::PathBuf::from(path)),
            None => std::env::var("FORGE_APP_CONFIG")
                .ok()
                .map(std::path::PathBuf::from),
        };
        if let Some(path) = override_path {
            // A pinned env path that does not exist is a hard error in
            // production; only fall back to mock when explicitly asked.
            if !path.exists() {
                if !explicit_mock {
                    return Err(ConfigError::FileNotFound(
                        path.display().to_string(),
                        "FORGE_* config override points to a missing file".to_string(),
                    ));
                }
            } else {
                match Self::load(&path) {
                    Ok(config) => return Self::apply_env_overrides(config),
                    Err(e) if !explicit_mock => return Err(e),
                    Err(_) => {}
                }
            }
        }

        // 2. Standard search paths
        let search_paths = [
            Some(std::path::PathBuf::from("forge.config.toml")),
            dirs::home_dir().map(|d| d.join(".forge/config.toml")),
        ];
        for path in search_paths.iter().flatten() {
            if path.exists() {
                if let Ok(config) = Self::load(path) {
                    return Self::apply_env_overrides(config);
                }
                // parse failure on an existing standard-path config: hard
                // error (production config is broken — surface it).
                return Self::load(path);
            }
        }

        // 3. No config anywhere: mock fallback ONLY on explicit selection.
        if explicit_mock {
            return Self::apply_env_overrides(Self::default_mock_config());
        }

        Err(ConfigError::NoConfigurationFound {
            hint: "set FORGE_MOCK=1 (or FORGE_PROVIDER=mock) to explicitly select the mock provider, or point FORGE_CONFIG at a forge.config.toml"
                .to_string(),
        })
    }

    /// Legacy alias kept for ambient subcommands (cost estimate, wake secret
    /// management) that can run without LLM resolution. Production agent
    /// entrypoints (check/run/serve/send) must use [`Self::try_load_or_default`]
    /// so broken launches hard-error instead of silently running on mock (#447).
    /// One documented exception: `check` treats *no configuration found* as a
    /// config with no skills, because it contacts no provider at all; a config
    /// that exists but fails to load is still an error there (#495).
    pub fn load_or_default() -> Result<Self, ConfigError> {
        match Self::try_load_or_default() {
            Ok(config) => Ok(config),
            Err(e) if std::env::var_os("FORGE_CONFIG").is_some() => Err(e),
            Err(e) => {
                // Preserve the historical ambient behavior for non-LLM
                // subcommands but be LOUD about it.
                eprintln!("warning: falling back to mock provider config: {e}");
                Self::apply_env_overrides(Self::default_mock_config())
            }
        }
    }

    /// Apply the `FORGE_*` environment overrides to an already-loaded config.
    /// Public so the #606 fixture-replay fallback lands on the same path as
    /// every other load, rather than skipping these checks.
    pub fn apply_env_overrides(mut config: ForgeConfig) -> Result<ForgeConfig, ConfigError> {
        // FORGE_STATIC_ROOT left core with static file serving (#485). A stale
        // variable must fail every loading path, never be silently ignored.
        if std::env::var_os("FORGE_STATIC_ROOT").is_some() {
            return Err(ConfigError::StaticRootRemoved);
        }

        config.resolve_env_vars();

        // FORGE_MOCK=1 or FORGE_PROVIDER=mock
        if std::env::var("FORGE_MOCK")
            .map(|v| v == "1")
            .unwrap_or(false)
        {
            config.llm.default = "mock".to_string();
            if !config.providers.contains_key("mock") {
                config.providers.insert(
                    "mock".to_string(),
                    ProviderConfig {
                        type_: "mock".to_string(),
                        model: Some("mock-model".to_string()),
                        api_key: None,
                        base_url: None,
                        fallback: None,
                        capabilities: None,
                        headers: None,
                        timeout_secs: None,
                        logprobs: None,
                        assumed_confidence: None,
                    },
                );
            }
        } else if let Ok(provider) = std::env::var("FORGE_PROVIDER") {
            config.llm.default = provider;
        }

        // FORGE_HOST / FORGE_PORT overrides
        if let Ok(host) = std::env::var("FORGE_HOST") {
            let server = config.server.get_or_insert(ServerConfig {
                host: None,
                port: None,
                cors_origins: None,
                removed_static: None,
                webhook_secrets: None,
            });
            server.host = Some(host);
        }
        if let Ok(port) = std::env::var("FORGE_PORT") {
            if let Ok(val) = port.parse::<u16>() {
                let server = config.server.get_or_insert(ServerConfig {
                    host: None,
                    port: None,
                    cors_origins: None,
                    removed_static: None,
                    webhook_secrets: None,
                });
                server.port = Some(val);
            }
        }

        // FORGE_MAX_AGENTS override
        if let Ok(val) = std::env::var("FORGE_MAX_AGENTS") {
            if let Ok(n) = val.parse::<usize>() {
                let system = config.system.get_or_insert(SystemConfig {
                    max_agents: None,
                    max_memory_mb: None,
                    inbox_capacity: None,
                });
                system.max_agents = Some(n);
            }
        }

        // FORGE_BUDGET override
        if let Ok(budget) = std::env::var("FORGE_BUDGET") {
            let val = budget
                .parse::<f32>()
                .map_err(|_| ConfigError::InvalidBudget {
                    field: "FORGE_BUDGET (max_cost_usd)".to_string(),
                    value: budget.clone(),
                })?;
            if !val.is_finite() || val < 0.0 {
                return Err(ConfigError::InvalidBudget {
                    field: "FORGE_BUDGET (max_cost_usd)".to_string(),
                    value: budget,
                });
            }
            let budget_config = config.llm.budget.get_or_insert(BudgetConfig {
                max_cost_usd: None,
                max_total_tokens: None,
                alert_at_pct: None,
            });
            budget_config.max_cost_usd = Some(val);
        }

        config.validate_budget()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self
            .server
            .as_ref()
            .is_some_and(|server| server.removed_static.is_some())
        {
            return Err(ConfigError::StaticRemoved);
        }
        if !self.providers.contains_key(&self.llm.default) {
            return Err(ConfigError::UnknownProvider(format!(
                "default provider '{}' not defined in [providers]",
                self.llm.default
            )));
        }
        self.check_fallback_cycles()?;
        self.validate_budget()?;
        self.validate_costs()?;
        self.validate_confidence()?;
        Ok(())
    }

    fn validate_confidence(&self) -> Result<(), ConfigError> {
        let mut names: Vec<&String> = self.providers.keys().collect();
        names.sort();
        for name in names {
            if let Some(value) = self.providers[name].assumed_confidence {
                if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                    return Err(ConfigError::InvalidConfidence {
                        provider: name.clone(),
                        value: value.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_costs(&self) -> Result<(), ConfigError> {
        for (name, provider) in &self.providers {
            if let Some(caps) = provider.capabilities.as_ref() {
                for (field, value) in [
                    ("cost_per_1k_input", caps.cost_per_1k_input),
                    ("cost_per_1k_output", caps.cost_per_1k_output),
                ] {
                    if let Some(value) = value {
                        if !value.is_finite() || value < 0.0 {
                            return Err(ConfigError::InvalidCost {
                                field: format!("[providers.{name}.capabilities].{field}"),
                                value: value.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if let Some(embeddings) = self.embeddings.as_ref() {
            if let Some(value) = embeddings.cost_per_1k_tokens {
                if !value.is_finite() || value < 0.0 {
                    return Err(ConfigError::InvalidCost {
                        field: "[embeddings].cost_per_1k_tokens".to_string(),
                        value: value.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_budget(&self) -> Result<(), ConfigError> {
        let Some(budget) = self.llm.budget.as_ref() else {
            return Ok(());
        };
        if let Some(value) = budget.max_cost_usd {
            if !value.is_finite() || value < 0.0 {
                return Err(ConfigError::InvalidBudget {
                    field: "[llm.budget].max_cost_usd".to_string(),
                    value: value.to_string(),
                });
            }
        }
        Ok(())
    }

    fn check_fallback_cycles(&self) -> Result<(), ConfigError> {
        for (name, config) in &self.providers {
            let mut visited = vec![name.as_str()];
            let mut current = config.fallback.as_deref();
            while let Some(next) = current {
                if visited.contains(&next) {
                    return Err(ConfigError::CircularFallback(name.clone()));
                }
                visited.push(next);
                current = self.providers.get(next).and_then(|c| c.fallback.as_deref());
            }
        }
        Ok(())
    }

    pub fn resolve_env_vars(&mut self) {
        for config in self.providers.values_mut() {
            if let Some(key) = &config.api_key {
                config.api_key = Some(expand_env_var(key));
            }
            if let Some(url) = &config.base_url {
                config.base_url = Some(expand_env_var(url));
            }
            // #432: model names get the same treatment so deploy-specific
            // model selection can live outside committed config files
            // (e.g. model = "${MODEL_NAME}").
            if let Some(model) = &config.model {
                config.model = Some(expand_env_var(model));
            }
        }
        if let Some(ref mut web) = self.web {
            if let Some(key) = &web.search_api_key {
                web.search_api_key = Some(expand_env_var(key));
            }
            if let Some(url) = &web.search_url {
                web.search_url = Some(expand_env_var(url));
            }
        }
    }

    pub fn default_mock_config() -> Self {
        let mut providers = HashMap::new();
        providers.insert(
            "mock".to_string(),
            ProviderConfig {
                type_: "mock".to_string(),
                model: Some("mock-model".to_string()),
                api_key: None,
                base_url: None,
                fallback: None,
                capabilities: None,
                headers: None,
                timeout_secs: None,
                logprobs: None,
                assumed_confidence: None,
            },
        );
        Self {
            llm: LLMConfig {
                default: "mock".to_string(),
                routing: None,
                budget: None,
            },
            providers,
            server: None,
            system: None,
            web: None,
            exec: None,
            skills: None,
            embeddings: None,
            storage: None,
        }
    }
}

fn expand_env_var(s: &str) -> String {
    if s.starts_with("${") && s.ends_with('}') {
        let var_name = &s[2..s.len() - 1];
        std::env::var(var_name).unwrap_or_else(|_| {
            eprintln!("Warning: env var {} not set", var_name);
            String::new()
        })
    } else {
        s.to_string()
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found at '{0}': {1}")]
    FileNotFound(String, String),
    #[error("config parse error: {0}")]
    ParseError(String),
    /// #625: a config file exists but failed to parse or validate; naming the
    /// file lets an explicit `FORGE_CONFIG` override be traced to its path.
    #[error("config file '{path}' is invalid: {source}")]
    InvalidConfig {
        path: String,
        #[source]
        source: Box<ConfigError>,
    },
    #[error("unknown provider: {0}")]
    UnknownProvider(String),
    #[error("circular fallback chain starting at '{0}'")]
    CircularFallback(String),
    /// #602: a configured budget limit must be finite and non-negative.
    #[error("invalid {field}: must be a finite number >= 0 (got '{value}')")]
    InvalidBudget { field: String, value: String },
    /// #602: configured per-1k-token prices must be finite and non-negative.
    #[error("invalid {field}: must be a finite number >= 0 (got '{value}')")]
    InvalidCost { field: String, value: String },
    /// #814: `assumed_confidence` must be a finite number in 0..1.
    #[error(
        "invalid [providers.{provider}].assumed_confidence: must be a finite number between 0 and 1 (got '{value}')"
    )]
    InvalidConfidence { provider: String, value: String },
    /// #485: `[server.static]` left core with static file serving.
    #[error("`[server.static]` was removed in v0.3: serve static files from the app or a web server (see CHANGELOG, #485)")]
    StaticRemoved,
    /// #485: the `FORGE_STATIC_ROOT` env override left core with the same.
    #[error("`FORGE_STATIC_ROOT` was removed in v0.3: serve static files from the app or a web server (see CHANGELOG, #485)")]
    StaticRootRemoved,
    /// #447: no config file found and mock was not explicitly selected.
    /// Production runs must hard-error rather than silently degrade to the
    /// mock provider (indistinguishable `mock response` output).
    #[error(
        "no forge.config.toml found — refusing to silently fall back to the mock provider ({hint})"
    )]
    NoConfigurationFound { hint: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mock_config_is_valid() {
        let config = ForgeConfig::default_mock_config();
        assert_eq!(config.llm.default, "mock");
        assert!(config.providers.contains_key("mock"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn config_rejects_non_finite_and_negative_costs() {
        for value in ["nan", "inf", "-inf", "-1.0"] {
            for field in ["cost_per_1k_input", "cost_per_1k_output"] {
                let toml_str = format!(
                    r#"[llm]
default = "mock"

[providers.mock]
type = "mock"

[providers.mock.capabilities]
{field} = {value}
"#
                );
                let err = ForgeConfig::from_toml_str(&toml_str)
                    .expect_err("invalid provider cost must be rejected");
                assert!(
                    err.to_string().contains(field),
                    "error must name {field}: {err}"
                );
            }
        }

        for value in ["nan", "inf", "-1.0"] {
            let toml_str = format!(
                r#"[llm]
default = "mock"

[providers.mock]
type = "mock"

[embeddings]
provider = "mock"
cost_per_1k_tokens = {value}
"#
            );
            let err = ForgeConfig::from_toml_str(&toml_str)
                .expect_err("invalid embedding cost must be rejected");
            assert!(
                err.to_string().contains("cost_per_1k_tokens"),
                "error must name cost_per_1k_tokens: {err}"
            );
        }
    }

    #[test]
    fn unknown_default_provider_rejected() {
        let config = ForgeConfig {
            llm: LLMConfig {
                default: "nonexistent".to_string(),
                routing: None,
                budget: None,
            },
            providers: HashMap::new(),
            server: None,
            system: None,
            web: None,
            exec: None,
            skills: None,
            embeddings: None,
            storage: None,
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::UnknownProvider(_))
        ));
    }

    #[test]
    fn circular_fallback_detected() {
        let mut providers = HashMap::new();
        providers.insert(
            "a".to_string(),
            ProviderConfig {
                type_: "mock".to_string(),
                model: None,
                api_key: None,
                base_url: None,
                fallback: Some("b".to_string()),
                capabilities: None,
                headers: None,
                timeout_secs: None,
                logprobs: None,
                assumed_confidence: None,
            },
        );
        providers.insert(
            "b".to_string(),
            ProviderConfig {
                type_: "mock".to_string(),
                model: None,
                api_key: None,
                base_url: None,
                fallback: Some("a".to_string()),
                capabilities: None,
                headers: None,
                timeout_secs: None,
                logprobs: None,
                assumed_confidence: None,
            },
        );
        let config = ForgeConfig {
            llm: LLMConfig {
                default: "a".to_string(),
                routing: None,
                budget: None,
            },
            providers,
            server: None,
            system: None,
            web: None,
            exec: None,
            skills: None,
            embeddings: None,
            storage: None,
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::CircularFallback(_))
        ));
    }

    #[test]
    fn expand_env_var_resolves() {
        std::env::set_var("FORGE_TEST_KEY_8", "secret123");
        assert_eq!(expand_env_var("${FORGE_TEST_KEY_8}"), "secret123");
        std::env::remove_var("FORGE_TEST_KEY_8");
    }

    #[test]
    fn expand_env_var_passthrough() {
        assert_eq!(expand_env_var("plain-string"), "plain-string");
    }

    #[test]
    fn expand_env_var_model_field() {
        // #432: ProviderConfig.model supports env expansion like api_key/base_url
        std::env::set_var("FORGE_TEST_MODEL_9", "my/provider-model");
        let toml = r#"
[llm]
default = "remote"

[providers.remote]
type = "openai-compat"
model = "${FORGE_TEST_MODEL_9}"
api_key = "${FORGE_TEST_KEY_MISSING_OK}"
"#;
        let mut config = ForgeConfig::from_toml_str(toml).expect("parse ok");
        config.resolve_env_vars();
        assert_eq!(
            config.providers["remote"].model.as_deref(),
            Some("my/provider-model"),
            "model must be expanded from the environment"
        );
        std::env::remove_var("FORGE_TEST_MODEL_9");
    }

    #[test]
    fn expand_env_var_model_literal_passthrough() {
        // #432 acceptance: literal model names still work unchanged
        let toml = r#"
[llm]
default = "remote"

[providers.remote]
type = "openai-compat"
model = "gpt-4o-mini"
"#;
        let mut config = ForgeConfig::from_toml_str(toml).expect("parse ok");
        config.resolve_env_vars();
        assert_eq!(
            config.providers["remote"].model.as_deref(),
            Some("gpt-4o-mini")
        );
    }

    #[test]
    fn parse_toml_config() {
        let toml_str = r#"
[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"
"#;
        let config: ForgeConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.llm.default, "mock");
        assert!(config.providers.contains_key("mock"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn server_static_table_is_rejected_with_a_pointer() {
        // #485 — static file serving left core in v0.3, so an old config must
        // fail loudly instead of silently serving nothing.
        let toml_str = r#"
[llm]
default = "mock"

[providers.mock]
type = "mock"

[server.static]
root = "public"
prefix = "/assets"
"#;
        let err = ForgeConfig::from_toml_str(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "`[server.static]` was removed in v0.3: serve static files from the app or a web server (see CHANGELOG, #485)"
        );
    }

    #[test]
    fn forge_static_root_env_var_is_rejected() {
        // #485 — the env override left core with static file serving. A stale
        // variable must fail config loading, not be silently ignored.
        let dir = std::env::temp_dir().join("forge_config_static_root_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forge.config.toml");
        std::fs::write(
            &path,
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n",
        )
        .unwrap();

        std::env::set_var("FORGE_CONFIG", &path);
        std::env::set_var("FORGE_STATIC_ROOT", "static");
        let result = ForgeConfig::try_load_or_default();
        // Clear the env before asserting so a failure cannot leak the vars
        // into the other tests sharing this process.
        std::env::remove_var("FORGE_STATIC_ROOT");
        std::env::remove_var("FORGE_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            result.expect_err("stale FORGE_STATIC_ROOT must fail config loading").to_string(),
            "`FORGE_STATIC_ROOT` was removed in v0.3: serve static files from the app or a web server (see CHANGELOG, #485)"
        );
    }

    // ── #503 — [llm.routing] string and chain forms ────────────────────

    #[test]
    fn routing_parses_string_form() {
        let toml_str = r#"
[llm]
default = "deepseek"

[llm.routing]
plan = "deepseek"

[providers.deepseek]
type = "mock"
"#;
        let config: ForgeConfig = toml::from_str(toml_str).unwrap();
        let routing = config.llm.routing.expect("routing present");
        assert_eq!(routing["plan"].providers(), vec!["deepseek".to_string()]);
    }

    #[test]
    fn routing_parses_chain_form() {
        let toml_str = r#"
[llm]
default = "deepseek"

[llm.routing]
plan = ["deepseek", "glm"]
implement = "deepseek"

[providers.deepseek]
type = "mock"

[providers.glm]
type = "mock"
"#;
        let config: ForgeConfig = toml::from_str(toml_str).unwrap();
        let routing = config.llm.routing.expect("routing present");
        assert_eq!(
            routing["plan"].providers(),
            vec!["deepseek".to_string(), "glm".to_string()]
        );
        // Mixed table: the single-string form still resolves to a one-step
        // chain, so pre-#503 configs keep working unchanged.
        assert_eq!(
            routing["implement"].providers(),
            vec!["deepseek".to_string()]
        );
    }

    // ── #509 — invalid [llm.routing] values name the phase and the fix ──

    /// Load a config whose `[llm.routing]` body is `body` and return the error.
    fn routing_error(body: &str) -> String {
        let toml_str = format!(
            "[llm]\ndefault = \"mock\"\n\n[llm.routing]\n{body}\n\n[providers.mock]\ntype = \"mock\"\n"
        );
        ForgeConfig::from_toml_str(&toml_str)
            .expect_err("invalid [llm.routing] value must fail config load")
            .to_string()
    }

    fn assert_routing_error(body: &str, got: &str) {
        let err = routing_error(body);
        // The key path and the phase, not just toml's rendering of the value.
        assert!(err.contains("llm.routing"), "{body}: {err}");
        assert!(err.contains("phase 'plan'"), "{body}: {err}");
        assert!(
            err.contains("must be a provider name or a list of provider names"),
            "{body}: {err}"
        );
        assert!(err.contains(got), "{body}: {err}");
        // The #508 form leaked serde's internal type name instead.
        assert!(!err.contains("untagged enum"), "{body}: {err}");
    }

    #[test]
    fn routing_rejects_integer_value() {
        assert_routing_error("plan = 7", "(got integer)");
    }

    #[test]
    fn routing_rejects_table_value() {
        assert_routing_error("plan = { a = 1 }", "(got table)");
    }

    #[test]
    fn routing_rejects_non_string_chain_entries() {
        assert_routing_error("plan = [1, 2]", "(got array of integer)");
    }

    #[test]
    fn parse_toml_with_budget() {
        let toml_str = r#"
[llm]
default = "mock"

[llm.budget]
max_cost_usd = 5.0
alert_at_pct = 80

[providers.mock]
type = "mock"
"#;
        let config: ForgeConfig = toml::from_str(toml_str).unwrap();
        let budget = config.llm.budget.unwrap();
        assert_eq!(budget.max_cost_usd, Some(5.0));
        assert_eq!(budget.alert_at_pct, Some(80));
    }
}
