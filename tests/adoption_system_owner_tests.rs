// Regression tests for #640: a system and its wardens run and stop under one
// run owner. Every test uses MockProvider and explicit synchronisation only.
//
// Each test states whether it fails without the change it guards: see the
// `// Guards:` line above each test, which also states whether it fails without
// the change it guards.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::{ForgeConfig, SystemConfig};
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::AgentSignal;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::RuntimeError;
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::Admission;
use forge::tracer::Tracer;
use tokio::sync::mpsc;
use tokio::sync::Notify;

const SHUTDOWN_JOIN_LIMIT: Duration = Duration::from_secs(3);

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

fn payload(event_name: &str) -> EventPayload {
    let mut fields = HashMap::new();
    fields.insert(
        "n".to_string(),
        ConfidentValue::deterministic(Value::Number(1.0)),
    );
    EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    }
}

async fn publish(bus: &SharedEventBus, event_name: &str) -> usize {
    bus.read().await.publish(&payload(event_name))
}

async fn wait_event(rx: &mut mpsc::UnboundedReceiver<String>, want: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let label = rx
                .recv()
                .await
                .expect("provider event channel closed before the expected event");
            if label == want {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for provider event {want:?}"));
}

/// MockProvider-backed provider with gated calls and named progress events.
struct GatedProvider {
    inner: MockProvider,
    events: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for GatedProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        if prompt.contains("detached gated call") {
            let _ = self.events.send("detached-started".to_string());
            self.release.notified().await;
            let _ = self.events.send("detached-done".to_string());
            return self.inner.complete(req).await;
        }
        if prompt.contains("bomb budget call") {
            let mut response = self.inner.complete(req).await?;
            response.cost_usd = 2.0;
            let _ = self.events.send("bomb-called".to_string());
            return Ok(response);
        }
        if prompt.contains("worker boot") {
            let _ = self.events.send("worker-boot".to_string());
        }
        self.inner.complete(req).await
    }
}

fn gated_providers() -> (
    Arc<ProviderRegistry>,
    mpsc::UnboundedReceiver<String>,
    Arc<Notify>,
) {
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(GatedProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            events: events_tx,
            release: release.clone(),
        }),
    );
    (Arc::new(registry), events_rx, release)
}

/// Provider that reports agent boot and then parks one call in a synchronous
/// section the test releases explicitly.
struct BlockingProvider {
    inner: MockProvider,
    events: mpsc::UnboundedSender<String>,
    done: mpsc::UnboundedSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl LLMProvider for BlockingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        if prompt.contains("blocker boot") {
            let _ = self.events.send("blocker-boot".to_string());
        } else if prompt.contains("worker boot") {
            let _ = self.events.send("worker-boot".to_string());
        } else if prompt.contains("blocker blocking call") {
            let _ = self.events.send("blocker-entered".to_string());
            let _ = tokio::task::block_in_place(|| {
                self.release
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv()
            });
            let _ = self.done.send(());
        }
        self.inner.complete(req).await
    }
}

struct CountingProvider {
    inner: MockProvider,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LLMProvider for CountingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.complete(req).await
    }
}

fn build_runtime(
    src: &str,
    providers: Arc<ProviderRegistry>,
    tracer: Option<Tracer>,
    config: Option<&SystemConfig>,
    tracker: Option<CostTracker>,
) -> SystemRuntime {
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime = SystemRuntime::new(&decl, &program, providers, tracer, config)
        .expect("system runtime builds");
    if let Some(tracker) = tracker {
        runtime = runtime.with_run_record(Arc::new(Mutex::new(Vec::new())), false, Some(tracker));
    }
    runtime
}

// ── Budget and retry-limit stops ─────────────────────────────────────────────

const BUDGET_SYSTEM: &str = r#"use
  llm.reason

event Bomb
  n: Number

event Idle
  n: Number

agent worker
  subscribe Bomb
  on Bomb(n: Number)
    result = reason "bomb budget call"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

agent detached
  on start
    result = reason "detached gated call"
    say "detached-done"

agent parent
  subscribe Idle
  on start
    spawn detached as "kid"
  on Idle(n: Number)
    say "idle"

system budgeted
  use
    p: parent
    w: worker
"#;

// Guards: budget stop through the system owner (owner.stop unregisters and
// unsubscribes warded, unsupervised and detached agents).
// Fails without this change: the system has no owner admission for warded,
// unsupervised and detached work, so the owner state and bus-cleanup
// assertions cannot hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_stop_clears_warded_unsupervised_and_detached_work() {
    let (providers, mut events, release) = gated_providers();
    let tracker = CostTracker::new(Some(0.001), 100);
    let runtime = build_runtime(BUDGET_SYSTEM, providers, None, None, Some(tracker));
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let system = tokio::spawn(async move { runtime.start().await });
    wait_event(&mut events, "detached-started").await;
    publish(&bus, "Bomb").await;

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the budget stop must terminate the system")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "expected BudgetExceeded, got {result:?}"
    );
    assert!(owner.owned_instances().is_empty());
    assert_eq!(owner.running(), 0);
    assert!(registry.read().await.find_all().is_empty());
    assert_eq!(
        publish(&bus, "Idle").await,
        0,
        "a stopped run must have no subscribers left on the bus"
    );
    release.notify_waiters();
}

const RETRY_SYSTEM: &str = r#"use
  llm.reason

event Trigger
  n: Number

event Idle
  n: Number

agent worker
  subscribe Trigger
  on Trigger(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 1 per 10s then escalate

agent detached
  on start
    result = reason "detached gated call"
    say "detached-done"

agent parent
  subscribe Idle
  on start
    spawn detached as "kid"
  on Idle(n: Number)
    say "idle"

system retrying
  use
    p: parent
    w: worker
"#;

// Guards: retry-limit stop through the system owner clears all owned work and
// subscriptions.
// Fails without this change: the warden's terminal path runs outside the
// system owner and leaves the run's instances/subscriptions to separate waits
// instead of the one owner stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_limit_stop_clears_warded_unsupervised_and_detached_work() {
    let (providers, mut events, release) = gated_providers();
    let runtime = build_runtime(RETRY_SYSTEM, providers, None, None, None);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let system = tokio::spawn(async move { runtime.start().await });
    wait_event(&mut events, "detached-started").await;
    publish(&bus, "Trigger").await;

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the retry-limit stop must terminate the system")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    assert!(owner.owned_instances().is_empty());
    assert_eq!(owner.running(), 0);
    assert!(registry.read().await.find_all().is_empty());
    assert_eq!(
        publish(&bus, "Idle").await,
        0,
        "a stopped run must have no subscribers left on the bus"
    );
    release.notify_waiters();
}

// ── Partial startup ──────────────────────────────────────────────────────────

// Guards: the start gate stays closed while the owner stops already-started
// agents, so the first agent's `on start` handler never runs.
// Fails without this change: the gate is dropped before the error returns, so
// it reads as open and the first agent runs its handler (provider called).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_startup_stops_the_first_agent_before_it_runs_on_start() {
    let src = r#"use
  llm.reason

agent first
  on start
    result = reason "first on start"
    say result

agent second
  on start
    say "second"

system partial
  use
    f: first
    s: second
"#;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(CountingProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            calls: calls.clone(),
        }),
    );
    let config = SystemConfig {
        max_agents: Some(1),
        max_memory_mb: None,
    };
    let runtime = build_runtime(src, Arc::new(providers), None, Some(&config), None);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("partial startup must return the second agent's error");
    assert!(
        matches!(result, Err(RuntimeError::Unsupported(ref message)) if message.contains("max_agents")),
        "expected the second agent's max_agents error, got {result:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the first agent's `on start` handler must never run"
    );
    assert!(owner.owned_instances().is_empty());
    assert_eq!(owner.running(), 0);
    assert!(registry.read().await.find_all().is_empty());
}

// ── Restart and normal completion ────────────────────────────────────────────

const RESTART_SYSTEM: &str = r#"use
  llm.reason

event Trigger
  n: Number

agent worker
  subscribe Trigger
  on start
    result = reason "worker boot"
    say result
  on Trigger(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system restarting
  use
    w: worker
"#;

// Guards: `on crash: restart` does not seal the owner and forgets the old
// instance id; the restarted instance is owned and the old one is not.
// Fails without this change: `stop_agents` leaves the old id owned, or the
// restarted instance is never owned by the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_restart_does_not_seal_the_owner() {
    let (providers, mut events, _release) = gated_providers();
    let runtime = build_runtime(RESTART_SYSTEM, providers, None, None, None);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let senders = runtime.collect_signal_senders();
    let worker_tx = senders
        .read()
        .await
        .get("worker")
        .cloned()
        .expect("warden signal sender for worker");

    let system = tokio::spawn(async move { runtime.start().await });
    wait_event(&mut events, "worker-boot").await;
    let old_ids = owner.owned_instances();
    assert_eq!(old_ids.len(), 1, "only the original worker is owned");
    let old_id = old_ids[0];

    publish(&bus, "Trigger").await;
    wait_event(&mut events, "worker-boot").await;

    assert!(!owner.is_stopped(), "a restart must not seal the owner");
    let owned = owner.owned_instances();
    assert_eq!(owned.len(), 1, "only the restarted worker is owned");
    let new_id = owned[0];
    assert_ne!(new_id, old_id, "the replaced instance id must be forgotten");
    let instances = registry.read().await.find_by_name("worker");
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].instance_id, new_id);

    worker_tx
        .send(AgentSignal::Shutdown)
        .await
        .expect("warden signal channel open");
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("system must finish after shutdown")
        .expect("system task join");
    assert!(result.is_ok(), "system failed: {result:?}");
}

// Guards: normal completion leaves the owner open instead of sealing it.
// Fails without this change: normal completion called the error teardown,
// which seals the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_completion_leaves_the_owner_not_stopped() {
    let src = r#"agent alpha
  on start
    say "done"

system normal
  use
    a: alpha
"#;
    let runtime = build_runtime(src, mock_providers(), None, None, None);
    let owner = runtime.run_owner().clone();
    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("normal completion timed out");
    assert!(result.is_ok(), "normal system run failed: {result:?}");
    assert!(
        !owner.is_stopped(),
        "normal completion must not seal the owner"
    );
    assert_ne!(owner.admission(), Admission::Stopped);
    assert_eq!(owner.running(), 0);
}

// ── Terminal warden path under the system deadline ───────────────────────────

const BLOCKING_SYSTEM: &str = r#"use
  llm.reason

event Block
  n: Number

event Crash
  n: Number

agent blocker
  subscribe Block
  on start
    result = reason "blocker boot"
    say result
  on Block(n: Number)
    result = reason "blocker blocking call"
    say result

agent worker
  subscribe Crash
  on start
    result = reason "worker boot"
    say result
  on Crash(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

warden boss
  manages [blocker, worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 1 per 10s then escalate

system blocked
  use
    b: blocker
    w: worker
"#;

// Guards: a warden terminal path under a system seals and returns at once; the
// system's single wait reports the synchronously blocked agent as outstanding
// instead of adding a second STOP_JOIN_LIMIT wait.
// Fails without this change: the warden waits STOP_JOIN_LIMIT first, so the
// stop exceeds the system's single deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_warden_path_returns_at_once_and_reports_outstanding_task() {
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BlockingProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            events: events_tx,
            done: done_tx,
            release: Mutex::new(release_rx),
        }),
    );
    let runtime = build_runtime(
        BLOCKING_SYSTEM,
        Arc::new(providers),
        None,
        None,
        Some(CostTracker::new(Some(100.0), 100)),
    );
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let system = tokio::spawn(async move { runtime.start().await });
    let mut booted = HashSet::new();
    while booted.len() < 2 {
        let label = events_rx
            .recv()
            .await
            .expect("provider event channel closed during boot");
        if label == "blocker-boot" || label == "worker-boot" {
            booted.insert(label);
        }
    }

    assert_eq!(
        publish(&bus, "Block").await,
        1,
        "blocker must be subscribed"
    );
    wait_event(&mut events_rx, "blocker-entered").await;
    assert_eq!(publish(&bus, "Crash").await, 1, "worker must be subscribed");

    // The blocked agent is a real synchronous call on a worker thread, so this
    // test runs on real time. One second of scheduling slack keeps it stable
    // under parallel test load while still rejecting the old second wait
    // (STOP_JOIN_LIMIT + SHUTDOWN_JOIN_LIMIT = 5s).
    let start = Instant::now();
    let result = tokio::time::timeout(SHUTDOWN_JOIN_LIMIT + Duration::from_secs(1), system)
        .await
        .expect("the system stop must not add a second warden wait past its deadline")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    assert!(
        start.elapsed() >= SHUTDOWN_JOIN_LIMIT,
        "the stop must wait its deadline for a synchronously blocked task"
    );
    assert_eq!(
        owner.running(),
        1,
        "the blocked agent must be reported as outstanding"
    );
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());

    release_tx.send(()).expect("blocked provider released");
    let _ = tokio::time::timeout(Duration::from_secs(5), done_rx.recv()).await;
}

// ── Cancelled join during stop ───────────────────────────────────────────────

const CANCELLED_JOIN_SYSTEM: &str = r#"use
  llm.reason

event Boom
  n: Number

event Idle
  n: Number

agent worker
  subscribe Idle
  on start
    result = reason "worker boot"
    say result
  on Idle(n: Number)
    say "idle"

agent bomb
  subscribe Boom
  on Boom(n: Number)
    result = reason "bomb budget call"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system cancelling
  use
    w: worker
    b: bomb
"#;

// Guards: a cancelled join while the owner is stopped is not a crash; the
// warden writes no `ward_action` trace and does not restart.
// Fails without this change: the cancelled join is classified as Crash and
// writes a `ward_action` trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_join_during_stop_writes_no_ward_action_trace() {
    let (providers, mut events, _release) = gated_providers();
    let tracer = Tracer::with_capture();
    let tracker = CostTracker::new(Some(0.001), 100);
    let runtime = build_runtime(
        CANCELLED_JOIN_SYSTEM,
        providers,
        Some(tracer.clone()),
        None,
        Some(tracker),
    );
    let bus = runtime.event_bus().clone();

    let system = tokio::spawn(async move { runtime.start().await });
    wait_event(&mut events, "worker-boot").await;
    publish(&bus, "Boom").await;

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the budget stop must terminate the system")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "expected BudgetExceeded, got {result:?}"
    );
    let ward_actions: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "ward_action")
        .collect();
    assert!(
        ward_actions.is_empty(),
        "a cancelled join during stop must not trace ward_action: {ward_actions:?}"
    );
}
