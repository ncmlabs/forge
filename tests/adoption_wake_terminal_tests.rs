// Regression tests for #624: a terminal error from a wake-created agent stops
// the system. Decisions 6-10 of the terminal-error-consumers plan are the
// contract: wake-created handles belong to the registry's detached list, the
// system monitor is the only consumer, a terminal wake error terminates the
// lifecycle before unregistering, and normal completion closes detached
// tracking under the registry write lock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent_lifecycle::AgentLifecycleError;
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::RuntimeError;
use forge::runtime::system::SystemRuntime;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

const WAKE_BUDGET_SRC: &str = include_str!("fixtures/adoption/wake/static/wake_budget.forge");
const WAKE_BUDGET_CONFIG: &str =
    include_str!("fixtures/adoption/wake/static/wake_budget.config.toml");
const WAKE_GATED_SRC: &str = include_str!("fixtures/adoption/wake/static/wake_gated.forge");

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn system_decl(program: &Program) -> SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

async fn publish(bus: &SharedEventBus, event_name: &str) {
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

async fn wait_for<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if condition().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn traced(tracer: &Tracer, event: &str, agent: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == event && value["agent"] == agent)
}

fn traced_say(tracer: &Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "say" && value["text"] == text)
}

struct FailingProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LLMProvider for FailingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Unavailable {
            provider: self.name.clone(),
            reason: "ordinary wake failure".to_string(),
        })
    }
}

struct PanickingProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LLMProvider for PanickingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        panic!("wake provider panic");
    }
}

struct AbortRaceProvider {
    name: String,
    caps: ProviderCapabilities,
    wake_started: mpsc::UnboundedSender<()>,
    wake_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for AbortRaceProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let (content, cost_usd) = if req.prompt.contains("wake gated call") {
            let _ = self.wake_started.send(());
            self.wake_release.notified().await;
            ("gated answer", 0.0)
        } else {
            assert!(
                req.prompt.contains("bomb budget call"),
                "unexpected prompt: {}",
                req.prompt
            );
            ("bomb answer", 2.0)
        };
        Ok(CompletionResponse {
            content: content.to_string(),
            tool_calls: Vec::new(),
            tokens_in: 1,
            tokens_out: 1,
            latency_ms: 1,
            model_used: "mock-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd,
            confidence: forge::llm::AnswerConfidence::measured(0.85),
        })
    }
}

struct GatedProvider {
    name: String,
    caps: ProviderCapabilities,
    cost_usd: f32,
    wake_started: mpsc::UnboundedSender<()>,
    wake_release: Arc<Notify>,
    wake_done: mpsc::UnboundedSender<()>,
    sibling_started: mpsc::UnboundedSender<()>,
    sibling_release: Arc<Notify>,
    sibling_done: mpsc::UnboundedSender<()>,
}

struct GateChannels {
    wake_started_rx: mpsc::UnboundedReceiver<()>,
    wake_done_rx: mpsc::UnboundedReceiver<()>,
    wake_release: Arc<Notify>,
    sibling_started_rx: mpsc::UnboundedReceiver<()>,
    sibling_done_rx: mpsc::UnboundedReceiver<()>,
    sibling_release: Arc<Notify>,
}

fn gated_providers(cost_usd: f32) -> (Arc<ProviderRegistry>, GateChannels) {
    let (wake_started, wake_started_rx) = mpsc::unbounded_channel();
    let (wake_done, wake_done_rx) = mpsc::unbounded_channel();
    let (sibling_started, sibling_started_rx) = mpsc::unbounded_channel();
    let (sibling_done, sibling_done_rx) = mpsc::unbounded_channel();
    let wake_release = Arc::new(Notify::new());
    let sibling_release = Arc::new(Notify::new());
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(GatedProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities {
                cost_per_1k_input_tokens: 1.0,
                cost_per_1k_output_tokens: 1.0,
                ..Default::default()
            },
            cost_usd,
            wake_started,
            wake_release: wake_release.clone(),
            wake_done,
            sibling_started,
            sibling_release: sibling_release.clone(),
            sibling_done,
        }),
    );
    (
        Arc::new(registry),
        GateChannels {
            wake_started_rx,
            wake_done_rx,
            wake_release,
            sibling_started_rx,
            sibling_done_rx,
            sibling_release,
        },
    )
}

#[async_trait]
impl LLMProvider for GatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let (started, release, done, cost_usd) = if req.prompt.contains("wake gated call") {
            (
                &self.wake_started,
                &self.wake_release,
                &self.wake_done,
                self.cost_usd,
            )
        } else {
            assert!(
                req.prompt.contains("sibling gated call"),
                "unexpected prompt: {}",
                req.prompt
            );
            (
                &self.sibling_started,
                &self.sibling_release,
                &self.sibling_done,
                0.0,
            )
        };
        let _ = started.send(());
        release.notified().await;
        let _ = done.send(());
        Ok(CompletionResponse {
            content: "gated answer".to_string(),
            tool_calls: Vec::new(),
            tokens_in: 1,
            tokens_out: 1,
            latency_ms: 1,
            model_used: "mock-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd,
            confidence: forge::llm::AnswerConfidence::measured(0.85),
        })
    }
}

async fn wait_gate(rx: &mut mpsc::UnboundedReceiver<()>, what: &str) {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("{what} channel closed"));
}

// (a) An agent retires, is re-created through the lifecycle, and its handler
// makes a priced call that crosses the budget while an idle sibling is alive:
// SystemRuntime::start() returns the budget error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_created_budget_error_fails_the_system_beside_an_idle_sibling() {
    let config = ForgeConfig::from_toml_str(WAKE_BUDGET_CONFIG).expect("priced mock config");
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock provider registry"));
    let tracker = config.cost_tracker();
    let program = parse_program(WAKE_BUDGET_SRC);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds")
        .with_run_record(output, false, Some(tracker.clone()));
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker to retire and leave the registry", || async {
        traced(&tracer, "AgentStarted", "worker")
            && traced(&tracer, "AgentShutdown", "worker")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake re-creates the retired worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("system must return the wake budget error")
        .expect("system task join")
        .expect_err("a wake-created budget error must fail the system");
    assert!(
        matches!(result, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {result:?}"
    );
    assert!(tracker.is_exhausted());
    assert!(
        lifecycle.is_terminated(),
        "a terminal wake error must terminate the lifecycle"
    );
    assert!(
        registry.read().await.find_all().is_empty(),
        "system stop must unregister every remaining instance"
    );
}

// (b) Successful wake-created work keeps the system alive until it completes;
// its output is present.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_wake_work_keeps_the_system_alive_until_completion() {
    let (providers, mut gates) = gated_providers(0.0);
    let program = parse_program(WAKE_GATED_SRC);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let mut system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker and sibling to register", || async {
        let reg = registry.read().await;
        !reg.find_by_name("worker").is_empty() && !reg.find_by_name("sibling").is_empty()
    })
    .await;
    publish(&bus, "Init").await;
    wait_for("initial worker to retire", || async {
        traced(&tracer, "AgentShutdown", "worker")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    wait_gate(&mut gates.sibling_started_rx, "sibling gated call").await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake re-creates worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;
    wait_gate(&mut gates.wake_started_rx, "wake gated call").await;

    gates.sibling_release.notify_one();
    wait_gate(&mut gates.sibling_done_rx, "sibling completion").await;
    wait_for("sibling exit", || async {
        traced(&tracer, "AgentShutdown", "sibling")
            && registry.read().await.find_by_name("sibling").is_empty()
    })
    .await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !system.is_finished(),
        "system exited before wake-created work completed"
    );

    gates.wake_release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), &mut system)
        .await
        .expect("system must finish after wake-created work completes")
        .expect("system task join");
    assert!(result.is_ok(), "successful wake work failed: {result:?}");
    assert!(
        traced_say(&tracer, "wake-result"),
        "wake-created work output missing: {:?}",
        tracer.captured_log()
    );
    assert!(!lifecycle.is_terminated());
}

// (c) An ordinary failure removes the old instance id; the next wake creates a
// new id (was_already_live == false).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_wake_failure_removes_old_instance_and_next_wake_creates_new_one() {
    let src = r#"use
  llm.reason

event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    result = reason "ordinary wake failure"
    say result

system wake_ordinary
  use
    w: worker
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(FailingProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
            calls: calls.clone(),
        }),
    );
    let mut runtime = SystemRuntime::new(&decl, &program, Arc::new(providers), None, None)
        .expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let first = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("first wake spawns worker");
    assert!(!first.was_already_live);
    publish(&bus, "Wake").await;
    wait_for("ordinary wake failure to unregister", || async {
        calls.load(Ordering::SeqCst) == 1 && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert!(
        !lifecycle.is_terminated(),
        "an ordinary wake error must not terminate the lifecycle"
    );
    assert!(
        registry.read().await.get(&first.instance_id).is_none(),
        "ordinary failure must remove the old instance id"
    );

    let second = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("next wake spawns a fresh worker");
    assert!(!second.was_already_live);
    assert_ne!(second.instance_id, first.instance_id);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

// (d) After a terminal failure the next wake is rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_wake_failure_rejects_the_next_wake() {
    let src = r#"use
  llm.reason

event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    result = reason "wake budget call"
    say result

system wake_terminal
  use
    w: worker
"#;
    let config = ForgeConfig::from_toml_str(WAKE_BUDGET_CONFIG).expect("priced mock config");
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock provider registry"));
    let tracker = config.cost_tracker();
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime = SystemRuntime::new(&decl, &program, providers, None, None)
        .expect("system builds")
        .with_run_record(Arc::new(Mutex::new(Vec::new())), false, Some(tracker));
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake spawns worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;
    wait_for(
        "terminal wake failure to terminate and unregister",
        || async {
            lifecycle.is_terminated() && registry.read().await.find_by_name("worker").is_empty()
        },
    )
    .await;

    let error = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect_err("a wake after terminal failure must be rejected");
    assert!(
        matches!(error, AgentLifecycleError::Terminated(ref alias) if alias == "w"),
        "unexpected wake error: {error:?}"
    );
    assert!(
        registry.read().await.find_all().is_empty(),
        "a rejected wake must not spawn an agent"
    );
}

// (e) A wake racing the last agent's exit, consumed by the monitor: the wake
// handle is tracked before the last bound agent exits, so the monitor keeps the
// system alive and returns the wake task's terminal budget error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_tracked_before_last_exit_is_consumed_by_the_monitor() {
    let (providers, mut gates) = gated_providers(2.0);
    let tracker = forge::llm::cost_tracker::CostTracker::new(Some(0.001), 100);
    let program = parse_program(WAKE_GATED_SRC);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds")
        .with_run_record(
            Arc::new(Mutex::new(Vec::new())),
            false,
            Some(tracker.clone()),
        );
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let mut system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker and sibling to register", || async {
        let reg = registry.read().await;
        !reg.find_by_name("worker").is_empty() && !reg.find_by_name("sibling").is_empty()
    })
    .await;
    publish(&bus, "Init").await;
    wait_for("initial worker to retire", || async {
        traced(&tracer, "AgentShutdown", "worker")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    wait_gate(&mut gates.sibling_started_rx, "sibling gated call").await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake re-creates worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;
    wait_gate(&mut gates.wake_started_rx, "wake gated call").await;

    gates.sibling_release.notify_one();
    wait_gate(&mut gates.sibling_done_rx, "sibling completion").await;
    wait_for("sibling exit", || async {
        traced(&tracer, "AgentShutdown", "sibling")
            && registry.read().await.find_by_name("sibling").is_empty()
    })
    .await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !system.is_finished(),
        "system exited with the tracked wake handle still running"
    );

    gates.wake_release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), &mut system)
        .await
        .expect("system must consume the wake handle and return its error")
        .expect("system task join")
        .expect_err("a consumed terminal wake error must fail the system");
    assert!(
        matches!(result, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {result:?}"
    );
    assert!(tracker.is_exhausted());
    assert!(lifecycle.is_terminated());
}

// (e) A wake racing the last agent's exit, left running: the monitor closes
// detached tracking before the wake reaches its registry handoff, so the wake
// is accepted, its handle is not retained, and its task runs to completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_handed_off_after_close_is_left_running() {
    let (providers, mut gates) = gated_providers(0.0);
    let program = parse_program(WAKE_GATED_SRC);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let owner = runtime.run_owner().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker and sibling to register", || async {
        let reg = registry.read().await;
        !reg.find_by_name("worker").is_empty() && !reg.find_by_name("sibling").is_empty()
    })
    .await;
    publish(&bus, "Init").await;
    wait_for("initial worker to retire", || async {
        traced(&tracer, "AgentShutdown", "worker")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    wait_gate(&mut gates.sibling_started_rx, "sibling gated call").await;

    // Hold the registry read lock while the sibling exits, so the monitor
    // queues its unregister write; then block the wake handoff on the event bus
    // lock until the monitor has closed detached tracking and returned.
    let hold_registry = registry.read().await;
    gates.sibling_release.notify_one();
    wait_gate(&mut gates.sibling_done_rx, "sibling completion").await;
    wait_for("sibling shutdown", || async {
        traced(&tracer, "AgentShutdown", "sibling")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let hold_bus = bus.write().await;
    let wake_lifecycle = lifecycle.clone();
    let wake_task = tokio::spawn(async move { wake_lifecycle.rehydrate_or_spawn("w").await });
    tokio::task::yield_now().await;
    drop(hold_registry);

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("system must complete despite the pending wake")
        .expect("system task join");
    assert!(result.is_ok(), "the last agent exited cleanly: {result:?}");
    drop(hold_bus);

    let handle = tokio::time::timeout(Duration::from_secs(5), wake_task)
        .await
        .expect("wake handoff must complete after the close")
        .expect("wake task join")
        .expect("wake after close is still accepted");
    assert_eq!(handle.alias, "w");
    assert!(!handle.was_already_live);

    {
        let mut reg = registry.write().await;
        assert_eq!(
            reg.detached_running(Some(&owner)),
            0,
            "a handle tracked after the close must not be retained"
        );
        assert!(!reg.has_finished_detached(Some(&owner)));
        assert!(reg.take_detached_finished(Some(&owner)).is_empty());
    }

    publish(&bus, "Wake").await;
    wait_gate(&mut gates.wake_started_rx, "wake gated call").await;
    gates.wake_release.notify_one();
    wait_gate(&mut gates.wake_done_rx, "wake completion").await;
    wait_for("left-running wake to say its output", || async {
        traced_say(&tracer, "wake-result")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert!(
        !lifecycle.is_terminated(),
        "successful left-running wake must not terminate the lifecycle"
    );
}

// (g) Repeated wakes after the monitor ended do not grow the registry's
// retained handles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_wakes_after_monitor_ended_do_not_grow_retained_handles() {
    let src = r#"agent alpha
  on start
    say "done"

system normal
  use
    a: alpha
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime =
        SystemRuntime::new(&decl, &program, mock_providers(), None, None).expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let owner = runtime.run_owner().clone();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("normal system completion timed out");
    assert!(result.is_ok(), "normal system run failed: {result:?}");
    assert!(!lifecycle.is_terminated());

    for i in 0..25 {
        let handle = lifecycle
            .rehydrate_or_spawn("a")
            .await
            .unwrap_or_else(|e| panic!("wake {i} after completion rejected: {e}"));
        assert_eq!(handle.alias, "a");
        wait_for("post-completion wake agent to finish", || async {
            registry.read().await.find_by_name("alpha").is_empty()
        })
        .await;
    }

    let mut reg = registry.write().await;
    assert_eq!(reg.detached_running(Some(&owner)), 0);
    assert!(!reg.has_finished_detached(Some(&owner)));
    assert!(reg.take_detached_finished(Some(&owner)).is_empty());
    assert!(reg.abort_detached().is_empty());
}

// Ordinary completion unregisters before the task's result becomes available,
// even when the registry is contended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_under_registry_contention_unregisters_before_result_is_visible() {
    let (providers, mut gates) = gated_providers(0.0);
    let program = parse_program(WAKE_GATED_SRC);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let mut system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker and sibling to register", || async {
        let reg = registry.read().await;
        !reg.find_by_name("worker").is_empty() && !reg.find_by_name("sibling").is_empty()
    })
    .await;
    publish(&bus, "Init").await;
    wait_for("initial worker to retire", || async {
        traced(&tracer, "AgentShutdown", "worker")
            && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    wait_gate(&mut gates.sibling_started_rx, "sibling gated call").await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake re-creates worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;
    wait_gate(&mut gates.wake_started_rx, "wake gated call").await;

    let hold = registry.read().await;
    gates.wake_release.notify_one();
    wait_gate(&mut gates.wake_done_rx, "wake completion").await;
    wait_for("wake task shutdown path", || async {
        traced(&tracer, "AgentShutdown", "worker")
    })
    .await;
    gates.sibling_release.notify_one();
    wait_gate(&mut gates.sibling_done_rx, "sibling completion").await;
    wait_for("sibling shutdown path", || async {
        traced(&tracer, "AgentShutdown", "sibling")
    })
    .await;
    drop(hold);

    let result = tokio::time::timeout(Duration::from_secs(5), &mut system)
        .await
        .expect("system must finish after contention clears")
        .expect("system task join");
    assert!(result.is_ok(), "successful wake work failed: {result:?}");
    assert!(
        registry.read().await.get(&handle.instance_id).is_none(),
        "instance must be gone when the detached handle's result is available"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn task_aborted_before_first_poll_unregisters() {
    let src = r#"event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    say "woke"

system wake_early_abort
  use
    w: worker
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime =
        SystemRuntime::new(&decl, &program, mock_providers(), None, None).expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();

    let first = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake spawns worker");
    assert!(!first.was_already_live);
    assert!(
        registry.read().await.get(&first.instance_id).is_some(),
        "instance must be registered before the abort"
    );

    let handles = registry.write().await.abort_detached();
    assert_eq!(handles.len(), 1);
    for handle in handles {
        let _ = handle.await;
    }
    assert!(
        registry.read().await.get(&first.instance_id).is_none(),
        "task aborted before its first poll must unregister its instance"
    );
    assert!(registry.read().await.find_by_name("worker").is_empty());
}

// Wake-task cleanup holds on panic: the instance leaves the registry and the
// next wake creates a fresh instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_wake_task_unregisters_and_next_wake_spawns_new_instance() {
    let src = r#"use
  llm.reason

event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    result = reason "panic provider call"
    say result

system wake_panics
  use
    w: worker
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(PanickingProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
            calls: calls.clone(),
        }),
    );
    let mut runtime = SystemRuntime::new(&decl, &program, Arc::new(providers), None, None)
        .expect("system builds");
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let first = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("first wake spawns worker");
    assert!(!first.was_already_live);
    publish(&bus, "Wake").await;
    wait_for("panicking wake task to unregister", || async {
        calls.load(Ordering::SeqCst) == 1 && registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert!(
        registry.read().await.get(&first.instance_id).is_none(),
        "panicking task must remove the old instance id"
    );
    assert!(
        !lifecycle.is_terminated(),
        "a panic is not a terminal budget or retry-limit error"
    );

    let second = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("next wake spawns a fresh worker");
    assert!(!second.was_already_live);
    assert_ne!(second.instance_id, first.instance_id);

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

// A system stopping on another agent's terminal error aborts the running
// wake-created task; its instance must leave the registry before start returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_error_stop_removes_running_wake_instance() {
    let src = r#"use
  llm.reason

event Init
  n: Number

event Boom
  n: Number

event Wake
  n: Number

agent worker
  subscribe Init
  subscribe Wake
  on Init(n: Number)
    retire
  on Wake(n: Number)
    result = reason "wake gated call"
    say "wake-result"
    retire

agent bomb
  subscribe Boom
  on Boom(n: Number)
    result = reason "bomb budget call"
    say result

system wake_abort
  use
    w: worker
    b: bomb
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let (wake_started_tx, mut wake_started_rx) = mpsc::unbounded_channel();
    let wake_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(AbortRaceProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities {
                cost_per_1k_input_tokens: 1.0,
                cost_per_1k_output_tokens: 1.0,
                ..Default::default()
            },
            wake_started: wake_started_tx,
            wake_release,
        }),
    );
    let tracker = forge::llm::cost_tracker::CostTracker::new(Some(0.001), 100);
    let mut runtime = SystemRuntime::new(&decl, &program, Arc::new(providers), None, None)
        .expect("system builds")
        .with_run_record(
            Arc::new(Mutex::new(Vec::new())),
            false,
            Some(tracker.clone()),
        );
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    wait_for("worker and bomb to register", || async {
        let reg = registry.read().await;
        !reg.find_by_name("worker").is_empty() && !reg.find_by_name("bomb").is_empty()
    })
    .await;
    publish(&bus, "Init").await;
    wait_for("initial worker to retire", || async {
        registry.read().await.find_by_name("worker").is_empty()
    })
    .await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake re-creates worker");
    assert!(!handle.was_already_live);
    publish(&bus, "Wake").await;
    wait_gate(&mut wake_started_rx, "wake gated call").await;
    assert!(
        registry.read().await.get(&handle.instance_id).is_some(),
        "wake-created instance must be live before the stop"
    );

    publish(&bus, "Boom").await;
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("system must return the bomb's budget error")
        .expect("system task join")
        .expect_err("the bomb's budget error must fail the system");
    assert!(
        matches!(result, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {result:?}"
    );
    assert!(tracker.is_exhausted());
    assert!(
        registry.read().await.get(&handle.instance_id).is_none(),
        "aborted wake task must remove its instance before start returns"
    );
    assert!(
        registry.read().await.find_all().is_empty(),
        "stop must leave no instance registered"
    );
}

// Error teardown closes detached tracking and terminates the lifecycle, so a
// later wake is rejected and no detached handle is retained.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_system_error_rejects_wake_and_retains_no_detached_handle() {
    let src = r#"use
  llm.reason

agent worker
  on start
    result = reason "wake budget call"
    say result

system wake_terminal_system
  use
    w: worker
"#;
    let config = ForgeConfig::from_toml_str(WAKE_BUDGET_CONFIG).expect("priced mock config");
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock provider registry"));
    let tracker = config.cost_tracker();
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime = SystemRuntime::new(&decl, &program, providers, None, None)
        .expect("system builds")
        .with_run_record(Arc::new(Mutex::new(Vec::new())), false, Some(tracker));
    let lifecycle = runtime.ensure_lifecycle();
    let registry = runtime.instance_registry().clone();
    let owner = runtime.run_owner().clone();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system must return its terminal error")
        .expect_err("the priced call must fail the system");
    assert!(
        matches!(result, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {result:?}"
    );
    assert!(
        lifecycle.is_terminated(),
        "error teardown must terminate the lifecycle"
    );

    let error = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect_err("a wake after a terminal system error must be rejected");
    assert!(
        matches!(error, AgentLifecycleError::Terminated(ref alias) if alias == "w"),
        "unexpected wake error: {error:?}"
    );

    let mut reg = registry.write().await;
    assert_eq!(reg.detached_running(Some(&owner)), 0);
    assert!(!reg.has_finished_detached(Some(&owner)));
    assert!(reg.take_detached_finished(Some(&owner)).is_empty());
    assert!(reg.abort_detached().is_empty());
}
