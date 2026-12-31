// Regression tests for #602: the configured run budget stops the run.
//
// Decisions 13, 14, 15, 16, 20 and the tracker-sharing part of 17: post-call
// stop, one shared latched tracker, budget is never converted into success,
// terminal budget escalation with a warden, validated limits, accumulating
// sub-microdollar charges, and wake-created agents sharing the run tracker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{Program, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::cost_tracker::{BudgetError, CostTracker};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, EmbeddingProvider, EmbeddingRequest, EmbeddingResponse,
    LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::skill::{LoadedSkill, SkillManifest};
use forge::runtime::skill_executor::SkillExecutor;
use forge::runtime::skill_registry::SkillRegistry;
use forge::runtime::system::SystemRuntime;
use forge::runtime::vector_index::VectorIndex;
use forge::runtime::warded::AgentBlueprint;
use forge::tracer::Tracer;
use forge::types::{CapabilitySignature, ForgeType};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as AsyncCommand;

static CONFIG_ENV_LOCK: Mutex<()> = Mutex::new(());

// ── Helpers: priced, counting mock providers ─────────────────────────────────

struct CountingProvider {
    name: String,
    inner: MockProvider,
    calls: Arc<AtomicUsize>,
}

impl CountingProvider {
    fn new(name: &str, calls: Arc<AtomicUsize>) -> Self {
        Self {
            name: name.to_string(),
            inner: MockProvider::new(name)
                .with_default("mock response")
                .with_cost(Some(1.0), Some(1.0)),
            calls,
        }
    }
}

#[async_trait]
impl LLMProvider for CountingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.complete(req).await
    }
}

fn priced_providers(name: &str) -> (Arc<ProviderRegistry>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new(name);
    registry.register(name, Arc::new(CountingProvider::new(name, calls.clone())));
    (Arc::new(registry), calls)
}

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test program must parse")
}

fn system_decl(program: &Program) -> forge::ast::SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

struct PricedEmbeddingProvider {
    calls: Arc<AtomicUsize>,
    cost_usd: f32,
}

struct EmptyEmbeddingProvider {
    calls: Arc<AtomicUsize>,
    cost_usd: f32,
}

struct SignallingEmbeddingProvider {
    calls: Arc<AtomicUsize>,
    returned: Arc<tokio::sync::Notify>,
    cost_usd: f32,
}

struct BudgetTextFailingProvider {
    calls: Arc<AtomicUsize>,
}

struct ExhaustThenFailProvider {
    calls: Arc<AtomicUsize>,
    tracker: CostTracker,
    caps: ProviderCapabilities,
}

#[async_trait]
impl LLMProvider for ExhaustThenFailProvider {
    fn name(&self) -> &str {
        "primary"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Exhaust the shared tracker through a clone while this attempt is in
        // flight, then fail so the registry must decide about the fallback.
        let _ = self.tracker.record_usage(0, 0, 2.0);
        Err(ProviderError::Unavailable {
            provider: "primary".to_string(),
            reason: "primary failed after budget exhaustion".to_string(),
        })
    }
}

#[async_trait]
impl LLMProvider for BudgetTextFailingProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        // Cost-free capabilities: with no configured budget this provider error
        // must be demoted exactly as on the base revision.
        static CAPS: std::sync::OnceLock<ProviderCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| ProviderCapabilities {
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            ..Default::default()
        })
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Unavailable {
            provider: "mock".to_string(),
            reason: "budget exceeded: no credits left".to_string(),
        })
    }
}

fn demo_skill_registry() -> Arc<Mutex<SkillRegistry>> {
    let mut skills = SkillRegistry::new();
    skills.register(LoadedSkill {
        manifest: SkillManifest {
            name: "demo".to_string(),
            description: "demo skill".to_string(),
            capabilities: vec![],
            legacy_signature: Some(CapabilitySignature {
                inputs: vec![ForgeType::Text],
                output: ForgeType::Text,
            }),
            default_confidence: 0.9,
            timeout_secs: 30,
            allowed_tools: vec![],
        },
        instructions: "Do the demo task.".to_string(),
        path: PathBuf::from("demo/SKILL.md"),
    });
    Arc::new(Mutex::new(skills))
}

#[async_trait]
impl EmbeddingProvider for PricedEmbeddingProvider {
    fn name(&self) -> &str {
        "priced-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(EmbeddingResponse {
            embeddings: vec![vec![1.0, 0.0, 0.0, 0.0]],
            model_used: "priced-embed-model".to_string(),
            tokens_used: 10,
            cost_usd: self.cost_usd,
        })
    }
}

#[async_trait]
impl EmbeddingProvider for EmptyEmbeddingProvider {
    fn name(&self) -> &str {
        "empty-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(EmbeddingResponse {
            embeddings: vec![],
            model_used: "empty-embed-model".to_string(),
            tokens_used: 10,
            cost_usd: self.cost_usd,
        })
    }
}

#[async_trait]
impl EmbeddingProvider for SignallingEmbeddingProvider {
    fn name(&self) -> &str {
        "signalling-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.returned.notify_one();
        Ok(EmbeddingResponse {
            embeddings: vec![vec![1.0, 0.0, 0.0, 0.0]],
            model_used: "signalling-embed-model".to_string(),
            tokens_used: 10,
            cost_usd: self.cost_usd,
        })
    }
}

// ── Tracker contract (decisions 14, 16, 20) ──────────────────────────────────

#[test]
fn tracker_accumulates_sub_microdollar_charges_and_exhausts() {
    let tracker = CostTracker::new(Some(0.001), 100);
    let mut crossed = false;
    for _ in 0..3000 {
        if tracker.record_usage(0, 0, 0.0000004).is_err() {
            crossed = true;
            break;
        }
    }
    assert!(
        crossed,
        "sub-microdollar charges must accumulate to the limit"
    );
    assert!(tracker.is_exhausted());
    assert!(tracker.summary().total_cost_usd >= 0.001);
}

#[test]
fn tracker_exhaustion_latches_for_clones() {
    let tracker = CostTracker::new(Some(0.001), 100);
    let clone = tracker.clone();
    assert!(matches!(
        tracker.record_usage(0, 0, 0.002),
        Err(BudgetError::Exceeded { .. })
    ));
    assert!(tracker.is_exhausted());
    assert!(clone.is_exhausted());
    // Later zero-cost calls never clear the latch.
    clone.record_usage(0, 0, 0.0).unwrap();
    assert!(tracker.is_exhausted());
}

#[test]
fn zero_limit_is_exhausted_from_the_start_and_refuses_paid_calls() {
    let tracker = CostTracker::new(Some(0.0), 100);
    assert!(tracker.is_exhausted());
    assert!(matches!(
        tracker.check_exhausted(),
        Err(BudgetError::Exceeded { budget, .. }) if budget == 0.0
    ));
    assert!(matches!(
        tracker.record_usage(10, 10, 0.01),
        Err(BudgetError::Exceeded { .. })
    ));
}

#[test]
fn zero_cost_calls_never_exhaust() {
    let tracker = CostTracker::new(Some(0.001), 100);
    for _ in 0..1000 {
        tracker.record_usage(1, 1, 0.0).unwrap();
    }
    assert!(!tracker.is_exhausted());
    assert_eq!(tracker.summary().total_cost_usd, 0.0);
    assert_eq!(tracker.summary().total_tokens_in, 1000);

    let zero_budget = CostTracker::new(Some(0.0), 100);
    zero_budget.record_usage(1, 1, 0.0).unwrap();
    assert_eq!(zero_budget.summary().total_cost_usd, 0.0);
}

#[tokio::test]
async fn zero_limit_only_refuses_providers_the_call_resolves_to() {
    // The default provider is free; a priced provider exists in the registry
    // but this call never resolves to it, so a zero limit must not block it.
    let mut registry = ProviderRegistry::new("free");
    registry.register(
        "free",
        Arc::new(MockProvider::new("free").with_default("free response")),
    );
    let priced_calls = Arc::new(AtomicUsize::new(0));
    registry.register(
        "priced",
        Arc::new(CountingProvider::new("priced", priced_calls.clone())),
    );
    registry.set_phase_chain("plan", vec!["free".to_string()]);
    let registry = Arc::new(registry);
    let tracker = CostTracker::new(Some(0.0), 100);

    let free_program = parse_program(
        r#"
use
  llm.reason

fn main
  say reason "free default call"
"#,
    );
    let executor = TaskExecutor::new(free_program, registry.clone(), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);
    executor
        .run()
        .await
        .expect("a free call must run under a zero limit");
    assert_eq!(executor.outputs(), vec!["free response".to_string()]);

    let phase_program = parse_program(
        r#"
use
  llm.reason

fn main
  say reason "free phase call" for plan
"#,
    );
    let executor = TaskExecutor::new(phase_program, registry, None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);
    executor
        .run()
        .await
        .expect("a free phase-chain call must run under a zero limit");
    assert_eq!(executor.outputs(), vec!["free response".to_string()]);
    assert_eq!(priced_calls.load(Ordering::SeqCst), 0);
    assert_eq!(tracker.summary().total_cost_usd, 0.0);
}

#[test]
fn budget_messages_keep_tiny_amounts_distinguishable() {
    let tracker = CostTracker::new(Some(0.00001), 100);
    let err = tracker.record_usage(0, 0, 0.00002).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("budget exceeded: spent $"), "{msg}");
    assert!(
        !msg.contains("$0.0000 of $0.0000"),
        "tiny spent and budget must stay distinguishable: {msg}"
    );
    assert!(msg.contains("e-"), "expected scientific notation: {msg}");

    let rt = RuntimeError::BudgetExceeded {
        spent: 0.00002,
        budget: 0.00001,
    };
    let rt_msg = rt.to_string();
    assert!(rt_msg.contains("e-"), "{rt_msg}");
    assert!(
        !rt_msg.contains("$0.0000 of $0.0000"),
        "runtime error must keep tiny amounts distinguishable: {rt_msg}"
    );
}

#[test]
fn budget_error_and_trace_report_the_current_total_when_built() {
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();
    tracker.attach_tracer(tracer.clone());
    tracker.record_usage(0, 0, 0.002).unwrap_err();
    tracker.record_usage(0, 0, 0.003).unwrap_err();

    let spent = match tracker.check_exhausted().unwrap_err() {
        BudgetError::Exceeded { spent, .. } => spent,
    };
    assert!((spent - 0.005).abs() < 1e-4, "spent={spent}");
    assert!((tracker.summary().total_cost_usd - spent).abs() < 1e-6);

    let events: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "budget_exceeded")
        .collect();
    assert_eq!(events.len(), 1);
    assert!(
        (events[0].1["spent"].as_f64().unwrap() as f32 - spent).abs() < 1e-6,
        "trace spent must match the error and summary: {:?}",
        events[0].1
    );
    assert!(
        (events[0].1["limit"].as_f64().unwrap() as f32 - 0.001).abs() < 1e-6,
        "{:?}",
        events[0].1
    );
}

#[test]
fn reaching_the_limit_exactly_fails() {
    let tracker = CostTracker::new(Some(1.0), 100);
    assert!(tracker.record_usage(0, 0, 0.5).is_ok());
    let err = tracker
        .record_usage(0, 0, 0.5)
        .expect_err("spend reaching the limit exactly must fail");
    match err {
        BudgetError::Exceeded { spent, budget } => {
            assert_eq!(spent, budget);
        }
    }
    assert!(tracker.is_exhausted());

    let direct = CostTracker::new(Some(0.001), 100);
    assert!(matches!(
        direct.record_usage(0, 0, 0.001),
        Err(BudgetError::Exceeded { .. })
    ));
    assert!(direct.is_exhausted());
}

#[test]
fn negative_and_nan_limits_are_rejected_at_config_load() {
    for value in ["-0.5", "nan", "inf"] {
        let toml = format!(
            r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = {value}

[providers.mock]
type = "mock"
"#
        );
        let err = ForgeConfig::from_toml_str(&toml)
            .expect_err(&format!("limit {value} must be rejected"))
            .to_string();
        assert!(
            err.contains("max_cost_usd"),
            "error must name the field: {err}"
        );
    }
}

// ── Task program: post-call stop (decision 13) ──────────────────────────────

#[tokio::test]
async fn crossing_call_is_recorded_but_not_used_and_the_next_is_not_dispatched() {
    let program = parse_program(
        r#"
use
  llm.reason

task probe_call
  needs i: Number
  do
    verdict = reason "budget probe call {i}"
    say "after-call={i}"
    give "ok"

fn main
  say "before"
  probe_call(1)
  probe_call(2)
"#,
    );
    let (providers, calls) = priced_providers("mock");
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the crossing call must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { spent, budget } if spent > budget && budget == 0.001),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the crossing call may be dispatched"
    );
    let outputs = executor.outputs();
    assert_eq!(outputs, vec!["before".to_string()]);
    assert!(tracker.summary().total_cost_usd > 0.001);
    assert!(tracker.summary().total_tokens_in > 0);

    let log = tracer.captured_log();
    assert_eq!(
        log.iter()
            .filter(|(name, _)| name == "llm_response")
            .count(),
        1,
        "the crossing call's usage must be traced"
    );
    let budget_events: Vec<_> = log
        .iter()
        .filter(|(name, _)| name == "budget_exceeded")
        .collect();
    assert_eq!(budget_events.len(), 1, "one budget_exceeded event");
    let llm_pos = log
        .iter()
        .position(|(name, _)| name == "llm_response")
        .expect("response trace");
    let budget_pos = log
        .iter()
        .position(|(name, _)| name == "budget_exceeded")
        .expect("budget trace");
    assert!(
        llm_pos < budget_pos,
        "response trace must precede budget_exceeded: {log:?}"
    );
    assert!(budget_events[0].1["spent"].as_f64().unwrap() > 0.001);
    assert!((budget_events[0].1["limit"].as_f64().unwrap() - 0.001).abs() < 1e-6);
}

// ── try/or and provider fallback never convert the budget error ─────────────

#[tokio::test]
async fn try_or_re_raises_budget_exceeded_instead_of_using_fallback() {
    let program = parse_program(
        r#"
use
  llm.reason

fn main
  result = try reason "budget probe" or "fallback"
  say result
"#,
    );
    let (providers, calls) = priced_providers("mock");
    let tracker = CostTracker::new(Some(0.001), 100);
    let executor = TaskExecutor::new(program, providers, None).with_cost_tracker(tracker.clone());

    let err = executor
        .run()
        .await
        .expect_err("try/or must not turn budget exhaustion into a fallback");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(executor.outputs().is_empty());
}

#[tokio::test]
async fn provider_fallback_chain_does_not_make_a_second_call_after_exhaustion() {
    let calls_primary = Arc::new(AtomicUsize::new(0));
    let calls_fallback = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("primary");
    registry.register(
        "primary",
        Arc::new(CountingProvider::new("primary", calls_primary.clone())),
    );
    registry.register(
        "fallback",
        Arc::new(CountingProvider::new("fallback", calls_fallback.clone())),
    );
    registry.set_fallback("primary", "fallback");
    registry.set_phase_chain("plan", vec!["primary".to_string(), "fallback".to_string()]);

    let program = parse_program(
        r#"
use
  llm.reason

fn main
  say reason "budget probe" for plan
"#,
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    // Pre-exhaust the shared tracker: neither provider may be called.
    tracker.record_usage(0, 0, 0.002).unwrap_err();
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor.run().await.expect_err("budget must stop the run");
    assert!(matches!(err, RuntimeError::BudgetExceeded { .. }));
    assert_eq!(
        calls_primary.load(Ordering::SeqCst),
        0,
        "primary must not be called when the tracker is already exhausted"
    );
    assert_eq!(
        calls_fallback.load(Ordering::SeqCst),
        0,
        "fallback must not be called when the tracker is already exhausted"
    );
}

#[tokio::test]
async fn fallback_is_not_dispatched_when_budget_exhausts_in_flight() {
    let tracker = CostTracker::new(Some(1.0), 100);
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("primary");
    registry.register(
        "primary",
        Arc::new(ExhaustThenFailProvider {
            calls: primary_calls.clone(),
            tracker: tracker.clone(),
            caps: ProviderCapabilities {
                cost_per_1k_input_tokens: 1.0,
                cost_per_1k_output_tokens: 1.0,
                ..Default::default()
            },
        }),
    );
    registry.register(
        "fallback",
        Arc::new(CountingProvider::new("fallback", fallback_calls.clone())),
    );
    registry.set_phase_chain("plan", vec!["primary".to_string(), "fallback".to_string()]);

    let program = parse_program(
        r#"
use
  llm.reason

fn main
  say reason "budget probe" for plan
"#,
    );
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, Arc::new(registry), Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the chain must stop with the budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fallback_calls.load(Ordering::SeqCst),
        0,
        "fallback must not be dispatched after the tracker exhausts in flight"
    );
    assert!(tracker.is_exhausted());
    let budget_events = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "budget_exceeded")
        .count();
    assert_eq!(budget_events, 1);
}

// ── System without a warden propagates the budget error (decision 15) ───────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_without_warden_returns_budget_error_beside_an_idle_sibling() {
    let src = r#"
use
  llm.reason

event Idle
  n: Number

agent worker
  on start
    say "worker-before"
    result = reason "cross the budget"
    say "worker-after"

agent sibling
  subscribe Idle
  on Idle(n: Number)
    say "idle"

system s
  use
    w: worker
    b: sibling
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let (providers, calls) = priced_providers("mock");
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();
    let output = Arc::new(Mutex::new(Vec::new()));
    let runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds")
        .with_run_record(output.clone(), false, Some(tracker.clone()));

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the system must not hang beside an idle sibling");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "unexpected result: {result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(output.lock().unwrap().as_slice(), ["worker-before"]);
    let log = tracer.captured_log();
    assert_eq!(
        log.iter().filter(|(n, _)| n == "budget_exceeded").count(),
        1
    );
}

// ── Warded budget: always one terminal Budget Escalate (decision 15) ────────

fn warded_budget_source(budget_policy: &str) -> String {
    format!(
        r#"
use
  llm.reason

agent worker
  on start
    say "before-budget"
    result = reason "cross the budget"
    say "after-budget"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on timeout: restart, self
{budget_policy}

system guarded
  use
    work: worker
"#
    )
}

async fn assert_warded_budget_terminal(budget_policy: &str) {
    let src = warded_budget_source(budget_policy);
    let program = parse_program(&src);
    let decl = system_decl(&program);
    let (providers, calls) = priced_providers("mock");
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();
    let output = Arc::new(Mutex::new(Vec::new()));
    let runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds")
        .with_run_record(output.clone(), false, Some(tracker.clone()));

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the warded system must terminate at the budget");
    match result {
        Err(RuntimeError::BudgetExceeded { spent, budget }) => {
            assert!(spent > budget, "spent {spent} must exceed budget {budget}");
            assert_eq!(budget, 0.001);
        }
        other => panic!("expected BudgetExceeded, got {other:?} ({budget_policy:?})"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "no restart or retry dispatch"
    );
    assert_eq!(
        output.lock().unwrap().as_slice(),
        ["before-budget"],
        "the handler must not continue after the crossing call"
    );

    let log = tracer.captured_log();
    let budget_actions: Vec<_> = log
        .iter()
        .filter(|(name, v)| name == "ward_action" && v["failure_type"].as_str() == Some("Budget"))
        .collect();
    assert_eq!(
        budget_actions.len(),
        1,
        "exactly one Budget classification; policy={budget_policy:?}"
    );
    assert_eq!(
        budget_actions[0].1["response"].as_str(),
        Some("Escalate"),
        "the trace must name the action really taken"
    );
    assert_eq!(
        log.iter()
            .filter(|(name, v)| name == "ward_action" && v["response"].as_str() == Some("Restart"))
            .count(),
        0,
        "budget exhaustion must never restart"
    );
    assert_eq!(
        log.iter()
            .filter(|(name, v)| name == "ward_action" && v["failure_type"].as_str() == Some("Crash"))
            .count(),
        0,
        "budget must not also be counted as crash"
    );
    assert_eq!(
        log.iter()
            .filter(|(name, v)| name == "AgentStarted" && v["agent"].as_str() == Some("worker"))
            .count(),
        1,
        "no respawn after the terminal budget escalation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warded_budget_policy_restart_still_escalates_and_stops() {
    assert_warded_budget_terminal("  on budget: restart, self\n").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warded_budget_policy_downgrade_still_escalates_and_stops() {
    assert_warded_budget_terminal("  on budget: downgrade, self\n").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warded_budget_without_policy_still_escalates_and_stops() {
    assert_warded_budget_terminal("").await;
}

// ── Skills and embeddings cross the same shared tracker ─────────────────────

#[tokio::test]
async fn skill_llm_call_that_crosses_returns_budget_exceeded() {
    let mut registry = ProviderRegistry::new("mock");
    let calls = Arc::new(AtomicUsize::new(0));
    registry.register(
        "mock",
        Arc::new(CountingProvider::new("mock", calls.clone())),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();

    let skill_executor = Arc::new(
        SkillExecutor::new(Arc::new(registry), demo_skill_registry())
            .with_cost_tracker(tracker.clone())
            .with_tracer(Arc::new(tracer.clone())),
    );
    let program = parse_program(
        r#"
use
  skill.demo.run

fn main
  result = skill.demo.run("hello")
  say result
"#,
    );
    let (providers, _) = priced_providers("unused");
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_skill_executor(skill_executor)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the crossing skill call must fail");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(executor.outputs().is_empty());
    assert!(tracker.is_exhausted());

    let log = tracer.captured_log();
    let llm_pos = log
        .iter()
        .position(|(name, _)| name == "llm_response")
        .expect("skill response trace");
    let budget_pos = log
        .iter()
        .position(|(name, _)| name == "budget_exceeded")
        .expect("budget trace");
    assert!(
        llm_pos < budget_pos,
        "skill response trace must precede budget_exceeded: {log:?}"
    );
}

#[tokio::test]
async fn skill_provider_error_mentioning_budget_is_demoted_without_a_budget() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(BudgetTextFailingProvider {
            calls: calls.clone(),
        }),
    );
    let skill_executor = Arc::new(SkillExecutor::new(
        Arc::new(registry),
        demo_skill_registry(),
    ));
    let program = parse_program(
        r#"
use
  skill.demo.run

task run_skill
  do
    result = skill.demo.run("hello")
    when result.sure -> say "sure"
    else -> say "demoted"

fn main
  run_skill()
"#,
    );
    let (providers, _) = priced_providers("unused");
    let executor = TaskExecutor::new(program, providers, None)
        .with_skill_executor(skill_executor)
        .with_stdout_echo(false);

    executor
        .run()
        .await
        .expect("a provider error mentioning budget without a configured budget must be demoted");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor.outputs(),
        vec!["demoted".to_string()],
        "the skill error is demoted exactly as before"
    );
}

#[tokio::test]
async fn embedding_call_that_crosses_returns_budget_exceeded_without_publishing() {
    let program = parse_program(
        r#"
use
  data.embed

fn main
  id = data.embed("hello")
  say id
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(0.001), 100);
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider {
        calls: embed_calls.clone(),
        cost_usd: 0.01,
    });
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let executor = TaskExecutor::new(program, providers, None)
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the crossing embedding call must fail");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(embed_calls.load(Ordering::SeqCst), 1);
    assert!(executor.outputs().is_empty());
    assert_eq!(
        vector_index.lock().await.entry_count(),
        0,
        "the crossing embedding must not be published to the index"
    );
    assert!(tracker.is_exhausted());
}

#[tokio::test]
async fn free_mock_embedding_runs_under_a_zero_budget() {
    let program = parse_program(
        r#"
use
  data.embed

fn main
  id = data.embed("hello")
  say id
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(0.0), 100);
    let embed_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(
        forge::llm::providers::mock::MockEmbeddingProvider::new("mock-embed", 4),
    );
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let executor = TaskExecutor::new(program, providers, None)
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index.clone())
        .with_stdout_echo(false);

    executor
        .run()
        .await
        .expect("a zero-price mock embedding must run under a zero budget");
    assert_eq!(vector_index.lock().await.entry_count(), 1);
    assert_eq!(tracker.summary().total_cost_usd, 0.0);
}

#[tokio::test]
async fn priced_embedding_is_refused_before_dispatch_when_exhausted() {
    let program = parse_program(
        r#"
use
  data.embed

fn main
  id = data.embed("hello")
  say id
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(0.001), 100);
    tracker.record_usage(0, 0, 0.002).unwrap_err();
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider {
        calls: embed_calls.clone(),
        cost_usd: 0.01,
    });
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let executor = TaskExecutor::new(program, providers, None)
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("a paid embedding must be refused when exhausted");
    assert!(matches!(err, RuntimeError::BudgetExceeded { .. }));
    assert_eq!(embed_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn search_trace_reports_the_best_score() {
    let program = parse_program(
        r#"
use
  data.search

fn main
  results = data.search("query", 1)
  say "done"
"#,
    );
    let (providers, _) = priced_providers("unused");
    let embed_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        cost_usd: 0.0,
    });
    let mut index = VectorIndex::new(4, None).unwrap();
    index
        .insert("doc-1", "content", vec![0.5, 0.5, 0.5, 0.5], HashMap::new())
        .unwrap();
    let vector_index = Arc::new(tokio::sync::Mutex::new(index));
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_embeddings(embed_provider, vector_index)
        .with_stdout_echo(false);

    executor.run().await.expect("search succeeds");
    let log = tracer.captured_log();
    let search = log
        .iter()
        .find(|(name, data)| name == "llm_response" && data["operation"] == "search")
        .expect("search llm_response trace");
    let confidence = search.1["confidence"].as_f64().unwrap();
    assert!(
        (confidence - 0.5).abs() < 1e-4,
        "search trace must report the best score 0.5, got {confidence}"
    );
}

#[tokio::test]
async fn empty_search_embedding_returns_budget_error_and_records_charge() {
    let program = parse_program(
        r#"
use
  data.search

fn main
  results = data.search("query", 1)
  say "done"
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(0.001), 100);
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(EmptyEmbeddingProvider {
        calls: embed_calls.clone(),
        cost_usd: 0.01,
    });
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the crossing embedding call must fail with the budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(embed_calls.load(Ordering::SeqCst), 1);
    assert!((tracker.summary().total_cost_usd - 0.01).abs() < 1e-6);
    assert_eq!(tracker.summary().total_tokens_in, 10);
    let log = tracer.captured_log();
    let llm_pos = log
        .iter()
        .position(|(name, _)| name == "llm_response")
        .expect("search response trace");
    let budget_pos = log
        .iter()
        .position(|(name, _)| name == "budget_exceeded")
        .expect("budget trace");
    assert!(
        llm_pos < budget_pos,
        "response trace must precede budget_exceeded: {log:?}"
    );
}

#[tokio::test]
async fn cancelled_search_after_provider_return_is_accounted_once() {
    let program = parse_program(
        r#"
use
  data.search

fn main
  results = data.search("query", 1)
  say "done"
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(1.0), 100);
    let calls = Arc::new(AtomicUsize::new(0));
    let returned = Arc::new(tokio::sync::Notify::new());
    let embed_provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(SignallingEmbeddingProvider {
            calls: calls.clone(),
            returned: returned.clone(),
            cost_usd: 0.01,
        });
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index.clone())
        .with_stdout_echo(false);

    let lock = vector_index.lock().await;
    let handle = tokio::spawn(async move { executor.run().await });
    returned.notified().await;
    handle.abort();
    assert!(handle.await.is_err(), "the search task must be cancelled");
    drop(lock);

    let log = tracer.captured_log();
    let responses: Vec<_> = log
        .iter()
        .filter(|(name, data)| name == "llm_response" && data["operation"] == "search")
        .collect();
    assert_eq!(
        responses.len(),
        1,
        "cancelled search must be traced exactly once: {log:?}"
    );
    assert_eq!(responses[0].1["confidence"].as_f64().unwrap(), 0.0);
    assert_eq!(responses[0].1["tokens_in"].as_u64().unwrap(), 10);
    assert!((responses[0].1["cost_usd"].as_f64().unwrap() - 0.01).abs() < 1e-6);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let summary = tracker.summary();
    assert!((summary.total_cost_usd - 0.01).abs() < 1e-6);
    assert_eq!(summary.total_tokens_in, 10);
    assert_eq!(summary.total_tokens_out, 0);
}

#[tokio::test]
async fn cancelled_search_crossing_budget_is_traced_once_and_exhausts_the_run() {
    let program = parse_program(
        r#"
use
  data.search

fn main
  results = data.search("query", 1)
  say "done"
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(0.001), 100);
    let calls = Arc::new(AtomicUsize::new(0));
    let returned = Arc::new(tokio::sync::Notify::new());
    let embed_provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(SignallingEmbeddingProvider {
            calls: calls.clone(),
            returned: returned.clone(),
            cost_usd: 0.01,
        });
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index.clone())
        .with_stdout_echo(false);

    let lock = vector_index.lock().await;
    let handle = tokio::spawn(async move { executor.run().await });
    returned.notified().await;
    handle.abort();
    assert!(handle.await.is_err(), "the search task must be cancelled");
    drop(lock);

    let log = tracer.captured_log();
    assert_eq!(
        log.iter()
            .filter(|(name, data)| name == "llm_response" && data["operation"] == "search")
            .count(),
        1,
        "cancelled crossing search must be traced exactly once: {log:?}"
    );
    let llm_pos = log
        .iter()
        .position(|(name, data)| name == "llm_response" && data["operation"] == "search")
        .expect("search response trace");
    let budget_pos = log
        .iter()
        .position(|(name, _)| name == "budget_exceeded")
        .expect("budget trace");
    assert!(
        llm_pos < budget_pos,
        "response trace must precede budget_exceeded: {log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|(name, _)| name == "budget_exceeded")
            .count(),
        1,
        "one budget_exceeded event"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let summary = tracker.summary();
    assert!((summary.total_cost_usd - 0.01).abs() < 1e-6);
    assert_eq!(summary.total_tokens_in, 10);
    assert!(tracker.is_exhausted());

    let later_calls = Arc::new(AtomicUsize::new(0));
    let later_provider: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider {
        calls: later_calls.clone(),
        cost_usd: 0.01,
    });
    let later_vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let later_executor = TaskExecutor::new(
        parse_program(
            r#"
use
  data.embed

fn main
  id = data.embed("hello")
  say id
"#,
        ),
        priced_providers("unused").0,
        None,
    )
    .with_cost_tracker(tracker.clone())
    .with_embeddings(later_provider, later_vector_index)
    .with_stdout_echo(false);
    let err = later_executor
        .run()
        .await
        .expect_err("a later paid call must be refused after the crossing");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        later_calls.load(Ordering::SeqCst),
        0,
        "the refused call must not reach the provider"
    );
    let summary = tracker.summary();
    assert!((summary.total_cost_usd - 0.01).abs() < 1e-6);
    assert_eq!(summary.total_tokens_in, 10);
}

#[tokio::test]
async fn normal_search_settles_usage_once() {
    let program = parse_program(
        r#"
use
  data.search

fn main
  results = data.search("query", 1)
  say "done"
"#,
    );
    let (providers, _) = priced_providers("unused");
    let tracker = CostTracker::new(Some(1.0), 100);
    let calls = Arc::new(AtomicUsize::new(0));
    let returned = Arc::new(tokio::sync::Notify::new());
    let embed_provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(SignallingEmbeddingProvider {
            calls: calls.clone(),
            returned,
            cost_usd: 0.01,
        });
    let mut index = VectorIndex::new(4, None).unwrap();
    index
        .insert("doc-1", "content", vec![1.0, 0.0, 0.0, 0.0], HashMap::new())
        .unwrap();
    let vector_index = Arc::new(tokio::sync::Mutex::new(index));
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_cost_tracker(tracker.clone())
        .with_embeddings(embed_provider, vector_index)
        .with_stdout_echo(false);

    executor.run().await.expect("search succeeds");
    let log = tracer.captured_log();
    let responses: Vec<_> = log
        .iter()
        .filter(|(name, data)| name == "llm_response" && data["operation"] == "search")
        .collect();
    assert_eq!(
        responses.len(),
        1,
        "normal search must trace exactly one response: {log:?}"
    );
    assert!(
        (responses[0].1["confidence"].as_f64().unwrap() - 1.0).abs() < 1e-4,
        "confidence must be the best score"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let summary = tracker.summary();
    assert!((summary.total_cost_usd - 0.01).abs() < 1e-6);
    assert_eq!(summary.total_tokens_in, 10);
    assert_eq!(summary.total_tokens_out, 0);
}

// ── Wake-created agent shares the run's tracker (decision 17) ───────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_created_agent_uses_the_run_cost_tracker() {
    let src = r#"
use
  llm.reason

agent waker
  subscribe Wake
  on Wake
    result = reason "wake budget call"
    say result
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let (providers, calls) = priced_providers("mock");
    let tracker = CostTracker::new(Some(0.001), 100);
    let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(256);
    let tracer = Tracer::with_live(tx);

    let mut blueprints = HashMap::new();
    blueprints.insert(
        "waker".to_string(),
        AgentBlueprint {
            decl,
            states: None,
            program: program.clone(),
            registry: providers,
            tracer: Some(tracer),
            skill_executor: None,
            source: None,
        },
    );
    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
    let lifecycle = AgentLifecycle::new(
        Arc::new(blueprints),
        instance_registry,
        bus.clone(),
        None,
        None,
    )
    .with_cost_tracker(tracker.clone());

    lifecycle
        .rehydrate_or_spawn("waker")
        .await
        .expect("wake agent spawns");
    bus.read().await.publish(&EventPayload {
        event_name: "Wake".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });

    let mut saw_budget = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_budget {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(msg)) => {
                let event: serde_json::Value =
                    serde_json::from_str(&msg).expect("trace event json");
                if event["event"] == "budget_exceeded" {
                    saw_budget = true;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => panic!("wake-created agent never tripped the shared tracker"),
        }
    }
    assert!(saw_budget);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(tracker.is_exhausted());
    assert!(tracker.summary().total_cost_usd > 0.001);
}

// ── CLI: forge run with the budget fixture and overrides ────────────────────

fn forge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_forge")
}

fn run_fixture(config: &Path, extra_env: &[(&str, &str)]) -> std::process::Output {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let program = root.join("tests/fixtures/engineering_team/gaps/budget.forge");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::new(forge_bin());
    cmd.arg("run")
        .arg("--json")
        .arg(&program)
        .current_dir(dir.path())
        .env("FORGE_CONFIG", config)
        .env("HOME", dir.path())
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run forge binary")
}

fn json_stdout(output: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"))
}

#[test]
fn cli_budget_fixture_exits_one_after_exactly_one_llm_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("tests/fixtures/engineering_team/gaps/budget.config.toml");
    let output = run_fixture(&config, &[]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = json_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "runtime");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("budget exceeded: spent $")),
        "unexpected error envelope: {doc}"
    );
    assert_eq!(doc["data"]["summary"]["llm_calls"].as_u64(), Some(1));
    assert!(doc["data"]["summary"]["cost_usd"].as_f64().unwrap() > 0.001);
}

#[test]
fn cli_plain_mock_config_without_budget_runs_all_six_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("tests/fixtures/engineering_team/mock.config.toml");
    let output = run_fixture(&config, &[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = json_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["summary"]["llm_calls"].as_u64(), Some(6));
    let output_lines: Vec<&str> = doc["data"]["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        output_lines.contains(&"call=6 verdict=sure"),
        "{output_lines:?}"
    );
    assert!(output_lines.contains(&"calls=6"), "{output_lines:?}");
}

#[test]
fn cli_forge_budget_zero_with_priced_config_dispatches_nothing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("tests/fixtures/engineering_team/gaps/budget.config.toml");
    let output = run_fixture(&config, &[("FORGE_BUDGET", "0")]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = json_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["data"]["summary"]["llm_calls"].as_u64(), Some(0));
    assert_eq!(doc["data"]["summary"]["cost_usd"].as_f64(), Some(0.0));
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("budget exceeded: spent $")),
        "unexpected error envelope: {doc}"
    );
}

fn priced_config_for(dir: &Path, max_cost_usd: &str) -> PathBuf {
    let path = dir.join("priced.config.toml");
    std::fs::write(
        &path,
        format!(
            r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = {max_cost_usd}
alert_at_pct = 80

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#
        ),
    )
    .expect("write priced config");
    path
}

#[test]
fn binary_config_selection_honors_embedded_budget_and_disk_errors() {
    let _guard = CONFIG_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    let saved: Vec<(&str, Option<String>)> = [
        "FORGE_CONFIG",
        "FORGE_APP_CONFIG",
        "FORGE_BUDGET",
        "FORGE_MOCK",
        "FORGE_PROVIDER",
        "HOME",
    ]
    .into_iter()
    .map(|key| (key, std::env::var(key).ok()))
    .collect();
    for (key, _) in &saved {
        std::env::remove_var(key);
    }
    std::env::set_var("HOME", dir.path());

    let embedded = r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = 1.0
alert_at_pct = 80

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#;
    std::env::set_var("FORGE_BUDGET", "0");
    let embedded_config =
        ForgeConfig::resolve_for_binary(Some(embedded)).expect("embedded config resolves");
    assert_eq!(
        embedded_config.llm.budget.as_ref().unwrap().max_cost_usd,
        Some(0.0),
        "FORGE_BUDGET must apply to the embedded config"
    );
    std::env::remove_var("FORGE_BUDGET");

    let disk = dir.path().join("bad-budget.config.toml");
    std::fs::write(
        &disk,
        r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = -1.0

[providers.mock]
type = "mock"
"#,
    )
    .expect("write disk config");
    std::env::set_var("FORGE_CONFIG", &disk);
    let err = ForgeConfig::resolve_for_binary(Some(embedded))
        .expect_err("negative disk limit must fail, not fall back to embedded/mock");
    assert!(
        err.to_string().contains("max_cost_usd"),
        "error must name the field: {err}"
    );

    for (key, value) in saved {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

fn budget_env_clean(cmd: &mut AsyncCommand, config: &Path, dir: &Path) {
    cmd.current_dir(dir)
        .env("FORGE_CONFIG", config)
        .env("HOME", dir)
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT");
}

/// Wait until the server answers an HTTP request, not merely accepts a TCP
/// connection: a connection can succeed against another test's server that
/// inherited the `free_port` probe, or against the backlog before the accept
/// loop runs. Any HTTP response (including the fallback 404 for this probe
/// path) proves the server is answering. A child that exits early is
/// reported with its stderr instead of being waited on.
async fn wait_for_http_answer(child: &mut tokio::process::Child, port: u16, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!(
                    "forge serve exited before answering an HTTP request on port {port}: {status}; stderr: {stderr}"
                );
            }
            if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for forge serve to answer an HTTP request");
}

#[tokio::test]
async fn cli_serve_budget_is_shared_for_the_process_lifetime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("serve.forge");
    std::fs::write(
        &program,
        r#"#! boundary: server

use
  llm.reason

endpoint ask() -> Text
  answer = reason "priced serve call"
  give answer

endpoint ping() -> Text
  give "pong"
"#,
    )
    .expect("write program");
    let config = priced_config_for(dir.path(), "0.001");
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        listener.local_addr().unwrap().port()
    };

    let mut cmd = AsyncCommand::new(forge_bin());
    cmd.args(["serve", program.to_str().unwrap(), "--host", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    budget_env_clean(&mut cmd, &config, dir.path());
    let mut child = cmd.spawn().expect("spawn forge serve");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read server stdout")
                .unwrap_or_default();
            if line.starts_with("Listening on") {
                break;
            }
            if line.is_empty() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!("forge serve exited before listening; stderr: {stderr}");
            }
        }
    })
    .await
    .expect("forge serve did not start listening");

    wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();

    // The first priced request crosses the limit: the endpoint returns its
    // normal runtime-error response.
    let first = client
        .get(format!("{base}/ask"))
        .send()
        .await
        .expect("first request");
    assert_eq!(first.status(), 500);
    let first_body = first.text().await.unwrap();
    assert!(
        first_body.contains("budget exceeded:"),
        "unexpected first response: {first_body}"
    );

    // The latched tracker refuses the next paid request before dispatch, so
    // neither provider call nor spend changes.
    let second = client
        .get(format!("{base}/ask"))
        .send()
        .await
        .expect("second request");
    assert_eq!(second.status(), 500);
    let second_body = second.text().await.unwrap();
    assert_eq!(
        second_body, first_body,
        "a later paid request must not dispatch or add spend"
    );

    // Deterministic endpoints keep working after exhaustion.
    let ping = client
        .get(format!("{base}/ping"))
        .send()
        .await
        .expect("ping request");
    assert_eq!(ping.status(), 200);
    assert_eq!(ping.text().await.unwrap(), "pong");

    child.kill().await.ok();
}

#[tokio::test]
async fn cli_agent_repl_with_zero_budget_dispatches_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("repl.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

agent repl
  on start
    result = reason "should not dispatch"
    say result
"#,
    )
    .expect("write program");
    let config = priced_config_for(dir.path(), "1.0");

    let mut cmd = AsyncCommand::new(forge_bin());
    cmd.arg("agent")
        .arg(&program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("FORGE_BUDGET", "0")
        .kill_on_drop(true);
    budget_env_clean(&mut cmd, &config, dir.path());
    // budget_env_clean removes FORGE_BUDGET; force the zero override after it.
    cmd.env("FORGE_BUDGET", "0");
    let mut child = cmd.spawn().expect("spawn forge agent");
    let mut stdin = child.stdin.take().expect("child stdin");
    stdin
        .write_all(b"start\nquit\n")
        .await
        .expect("write REPL input");
    drop(stdin);
    let output = child.wait_with_output().await.expect("agent repl exits");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("mock response"),
        "zero budget must not dispatch: {stdout}"
    );
    assert!(
        stderr.contains("budget exceeded:"),
        "REPL should report budget exhaustion: {stderr}"
    );
}

#[test]
fn cli_replay_with_zero_budget_behaves_as_on_the_base() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("replay.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

fn main
  answer = reason "replay budget prompt"
  say answer
"#,
    )
    .expect("write program");
    let config = priced_config_for(dir.path(), "1.0");

    let clean = |cmd: &mut Command, extra_env: &[(&str, &str)]| {
        cmd.current_dir(dir.path())
            .env("FORGE_CONFIG", &config)
            .env("HOME", dir.path())
            .env_remove("FORGE_MOCK")
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("FORGE_BUDGET")
            .env_remove("FORGE_PROVIDER")
            .env_remove("FORGE_TRACE")
            .env_remove("FORGE_STORAGE_ROOT")
            .env_remove("FORGE_OUTPUT");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
    };

    let mut record_cmd = Command::new(forge_bin());
    record_cmd.args(["run", program.to_str().unwrap(), "--record"]);
    clean(&mut record_cmd, &[]);
    let recorded = record_cmd.output().expect("record run");
    assert!(
        recorded.status.success(),
        "record failed: {}",
        String::from_utf8_lossy(&recorded.stderr)
    );

    let mut replay_cmd = Command::new(forge_bin());
    replay_cmd.args(["test", program.to_str().unwrap()]);
    clean(&mut replay_cmd, &[("FORGE_BUDGET", "0")]);
    let replayed = replay_cmd.output().expect("replay run");
    assert!(
        replayed.status.success(),
        "replay under zero budget failed: {}",
        String::from_utf8_lossy(&replayed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&replayed.stdout),
        String::from_utf8_lossy(&recorded.stdout)
    );
}

#[test]
fn cli_budget_alert_warning_prints_once_per_tracker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("warn.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

fn main
  say reason "one"
  say reason "two"
  say reason "three"
"#,
    )
    .expect("write program");
    let config = dir.path().join("warn.config.toml");
    std::fs::write(
        &config,
        r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = 1.0
alert_at_pct = 0

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#,
    )
    .expect("write config");

    let mut cmd = Command::new(forge_bin());
    cmd.arg("run")
        .arg("--json")
        .arg(&program)
        .current_dir(dir.path())
        .env("FORGE_CONFIG", &config)
        .env("HOME", dir.path())
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT");
    let output = cmd.output().expect("run forge");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("[forge] budget warning:").count(),
        1,
        "alert warning must print once per tracker: {stderr}"
    );
}

#[test]
fn cli_invalid_forge_budget_forms_are_rejected_at_startup() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("tests/fixtures/engineering_team/gaps/budget.config.toml");
    for value in ["-1", "nan", "inf", "", "not-a-number"] {
        let output = run_fixture(&config, &[("FORGE_BUDGET", value)]);
        assert!(
            !output.status.success(),
            "FORGE_BUDGET={value:?} must fail at startup"
        );
        let doc = json_stdout(&output);
        assert_eq!(doc["status"], "error", "FORGE_BUDGET={value:?}: {doc}");
        let message = doc["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("FORGE_BUDGET") || message.contains("max_cost_usd"),
            "FORGE_BUDGET={value:?} error must name the field: {message}"
        );
    }
}

#[test]
fn cli_send_under_an_exhausted_budget_returns_the_budget_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("send.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

agent worker
  on ping
    result = reason "should not dispatch"
    say result
"#,
    )
    .expect("write program");
    let config = priced_config_for(dir.path(), "1.0");

    let mut cmd = Command::new(forge_bin());
    cmd.args(["send", "--json", program.to_str().unwrap(), "ping"])
        .current_dir(dir.path())
        .env("FORGE_CONFIG", &config)
        .env("HOME", dir.path())
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .env("FORGE_BUDGET", "0");
    let output = cmd.output().expect("run forge send");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = json_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "send");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("budget exceeded: spent $")),
        "unexpected envelope: {doc}"
    );
    assert_eq!(
        doc["data"]["output"].as_array().map(|a| a.len()),
        Some(0),
        "the handler must not continue after the budget refusal: {doc}"
    );
}
