// Regression tests for #640: a system and its wardens run and stop under one
// run owner. Every test uses MockProvider and explicit synchronisation only.
//
// Each test states whether it fails without the change it guards: see the
// `// Guards:` line above each test, which also states whether it fails without
// the change it guards.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use forge::ast::{Program, SystemDecl, TopLevel, WardenDecl};
use forge::config::{ForgeConfig, SystemConfig};
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentProcess, AgentSignal};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::{Admission, RunOwner};
use forge::runtime::warded::WardedRuntime;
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

fn warden_decl(program: &Program, name: &str) -> WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .expect("source must declare the warden")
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

async fn wait_events(rx: &mut mpsc::UnboundedReceiver<String>, wants: &[&str]) {
    let mut remaining: HashSet<String> = wants.iter().map(|w| w.to_string()).collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !remaining.is_empty() {
            let label = rx
                .recv()
                .await
                .expect("provider event channel closed before the expected events");
            remaining.remove(&label);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for provider events {wants:?}"));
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
        } else if prompt.contains("sibling boot") {
            let _ = self.events.send("sibling-boot".to_string());
        } else if prompt.contains("a boot") {
            let _ = self.events.send("a-boot".to_string());
        } else if prompt.contains("b boot") {
            let _ = self.events.send("b-boot".to_string());
        } else if prompt.contains("first boot") {
            let _ = self.events.send("first-boot".to_string());
            self.release.notified().await;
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
    assert_eq!(
        bus.read().await.subscriber_count("Idle"),
        0,
        "a leaked subscriber entry must not remain on the bus"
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
    assert_eq!(
        bus.read().await.subscriber_count("Idle"),
        0,
        "a leaked subscriber entry must not remain on the bus"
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
        inbox_capacity: None,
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

event Idle
  n: Number

agent worker
  subscribe Trigger
  on start
    result = reason "worker boot"
    say result
  on Trigger(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

agent sibling
  subscribe Idle
  on start
    result = reason "sibling boot"
    say result
  on Idle(n: Number)
    say "sibling idle"

warden boss
  manages [worker, sibling]
  on crash: restart, all
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system restarting
  use
    w: worker
    s: sibling
"#;

// Guards: `on crash: restart, all` does not seal the owner and forgets the old
// instance ids of both the crashed agent and the healthy sibling stopped by
// scope; the restarted instances are owned and the old ones are not.
// Fails without this change: `remove_agents` leaves the sibling's old id owned,
// or a restarted instance is never owned.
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
    wait_events(&mut events, &["worker-boot", "sibling-boot"]).await;
    let old_worker = registry.read().await.find_by_name("worker")[0].instance_id;
    let old_sibling = registry.read().await.find_by_name("sibling")[0].instance_id;
    let old_owned: HashSet<_> = owner.owned_instances().into_iter().collect();
    assert_eq!(old_owned.len(), 2, "both original agents are owned");
    assert!(old_owned.contains(&old_worker));
    assert!(old_owned.contains(&old_sibling));

    publish(&bus, "Trigger").await;
    wait_events(&mut events, &["worker-boot", "sibling-boot"]).await;

    assert!(!owner.is_stopped(), "a restart must not seal the owner");
    let owned = owner.owned_instances();
    assert_eq!(owned.len(), 2, "only the restarted agents are owned");
    assert!(
        !owned.contains(&old_worker),
        "the crashed instance id must be forgotten"
    );
    assert!(
        !owned.contains(&old_sibling),
        "the sibling stopped by scope must have its old id forgotten"
    );
    let reg = registry.read().await;
    let workers = reg.find_by_name("worker");
    let siblings = reg.find_by_name("sibling");
    assert_eq!(workers.len(), 1);
    assert_eq!(siblings.len(), 1);
    assert!(owned.contains(&workers[0].instance_id));
    assert!(owned.contains(&siblings[0].instance_id));
    assert_ne!(workers[0].instance_id, old_worker);
    assert_ne!(siblings[0].instance_id, old_sibling);
    drop(reg);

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

    // The blocked agent is a real synchronous call on a worker thread. This
    // cannot run under paused time on a current-thread runtime: the synchronous
    // block would occupy that runtime's only thread, so the timer could never
    // advance to the deadline. One second of scheduling slack keeps the real
    // time test stable under parallel test load while still rejecting the old
    // second wait (STOP_JOIN_LIMIT + SHUTDOWN_JOIN_LIMIT = 5s).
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

event Idle
  n: Number

agent worker
  subscribe Idle
  on start
    result = reason "worker boot"
    say result
  on Idle(n: Number)
    say "idle"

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
"#;

// Guards: a cancelled join while the owner is stopped is not a crash; the
// warden returns `Ok(())` and writes no `ward_action` trace. The owner is
// sealed directly, with no `Shutdown` signal racing the agent cancellation.
// Fails without this change: the cancelled join is classified as Crash and
// writes a `ward_action` trace (and the standalone run returns an error).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_join_during_stop_writes_no_ward_action_trace() {
    let (providers, mut events, _release) = gated_providers();
    let tracer = Tracer::with_capture();
    let program = parse_program(CANCELLED_JOIN_SYSTEM);
    let decl = warden_decl(&program, "boss");
    let mut runtime = WardedRuntime::new(decl, &program, providers, Some(tracer.clone()));
    let owner = RunOwner::new();
    runtime.set_run_owner(owner.clone());
    runtime.spawn_all().await.expect("warden spawns its agent");
    let warden = tokio::spawn(async move { runtime.run().await });

    wait_event(&mut events, "worker-boot").await;
    owner.seal();

    let result = tokio::time::timeout(Duration::from_secs(5), warden)
        .await
        .expect("the warden must return after the owner is sealed")
        .expect("warden task join");
    assert!(
        result.is_ok(),
        "a cancelled join during stop must return Ok(()), got {result:?}"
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

// Guards: a warden stops acting once the owner is stopped. A failure signal
// queued before the stop is stale: the warden returns `Ok(())` without handling
// it, so it records no `ward_action` and reports no retry-limit error.
// Fails without this change (#655): the queued `Stuck` signal trips the circuit
// breaker, so the warden records a `ward_action` and returns
// `RetryLimitExceeded`.
const QUEUED_SIGNAL_SYSTEM: &str = r#"use
  llm.reason

event Idle
  n: Number

agent worker
  subscribe Idle
  on start
    result = reason "worker boot"
    say result
  on Idle(n: Number)
    say "idle"

warden boss
  manages [worker]
  on stuck: restart, self
  max_retries 1 per 1s then escalate

system queued_signal
  use
    w: worker
"#;

#[tokio::test]
async fn a_signal_queued_before_the_stop_is_not_handled() {
    let (providers, _events, _release) = gated_providers();
    let tracer = Tracer::with_capture();
    let program = parse_program(QUEUED_SIGNAL_SYSTEM);
    let decl = warden_decl(&program, "boss");
    let mut runtime = WardedRuntime::new(decl, &program, providers, Some(tracer.clone()));
    let owner = RunOwner::new();
    // The documented order: every managed agent is an owner task.
    runtime.set_run_owner(owner.clone());
    runtime.spawn_all().await.expect("warden spawns its agent");
    let signal_tx = runtime.signal_sender();

    // No warden task exists yet, so nothing can observe the signal before the
    // owner is stopped: it is stale by construction, on every runtime.
    signal_tx
        .try_send(AgentSignal::Stuck {
            agent_name: "worker".to_string(),
        })
        .expect("signal queued");
    owner.seal();

    // The warden's first poll happens here, after the seal.
    let result = tokio::time::timeout(Duration::from_secs(5), runtime.run())
        .await
        .expect("the warden must return once the owner is stopped");
    assert!(
        result.is_ok(),
        "a stale signal must not fail the warden: {result:?}"
    );
    let actions: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "ward_action")
        .collect();
    assert!(
        actions.is_empty(),
        "a stale signal must not be handled: {actions:?}"
    );
}

/// Pins plan decision 14: an agent the owner admitted (spawned through
/// `try_spawn`) and then aborted by the stop's seal before its first poll traces
/// exactly one `AgentShutdown("aborted")`. It passes on d72d6db by design — it
/// is not a regression test for #655, but the case a refused spawn must not be
/// confused with: the process was admitted, so its abort is real and must stay
/// traced.
#[tokio::test]
async fn an_admitted_agent_sealed_before_its_first_poll_traces_one_abort() {
    let src = r#"agent sealed
  on start
    say "never"
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let mut process = AgentProcess::new(
        decl,
        None,
        mock_providers(),
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    )
    .with_run_owner(owner.clone());
    process.arm_for_run();

    let handle = owner
        .try_spawn(async move { process.run().await })
        .expect("an open owner admits the spawn");
    // No await between the spawn and the seal, so on the current-thread runtime
    // the admitted task cannot have been polled yet.
    owner.seal();
    assert!(
        handle.await.unwrap_err().is_cancelled(),
        "the seal aborts the admitted agent"
    );

    let log = tracer.captured_log();
    assert!(
        !log.iter().any(|(name, _)| name == "AgentStarted"),
        "the aborted task was polled before the seal: {log:?}"
    );
    let aborts: Vec<String> = log
        .iter()
        .filter(|(name, value)| name == "AgentShutdown" && value["agent"] == "sealed")
        .map(|(_, value)| value["reason"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        aborts,
        vec!["aborted"],
        "exactly one aborted shutdown: {log:?}"
    );
}

// ── The wake service stops with the seal (#655) ─────────────────────────────

/// A clock the test drives, so the schedule is only due when the test says so.
#[derive(Clone)]
struct TestClock(Arc<AtomicUsize>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn set(&self, ms: u64) {
        self.0.store(ms as usize, Ordering::SeqCst);
    }
}

impl forge::runtime::clock::Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
}

/// One unsupervised agent with a high-precision schedule that emits on every
/// fire, and a bomb handler the test crosses the budget with.
const SCHEDULED_STOP_SYSTEM: &str = r#"use
  llm.reason

event Bomb
  n: Number

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: wake
    emit: Beat
  subscribe Bomb
  on start
    result = reason "worker boot"
    say result
  on Bomb(n: Number)
    result = reason "bomb budget call"
    say result

system scheduled_stop
  use
    w: worker
"#;

/// Guards: the run tells the wake service to stop the moment it is sealed, so a
/// schedule that becomes due while the stop is still waiting cannot fire.
/// Fails without this change (#655): the service is only shut down after the
/// stop's waits, so the due schedule fires inside that window.
#[tokio::test(start_paused = true)]
async fn the_wake_service_stops_with_the_seal() {
    let (providers, mut events, _release) = gated_providers();
    let tracer = Tracer::with_capture();
    let clock = TestClock::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("storage"));
    let program = parse_program(SCHEDULED_STOP_SYSTEM);
    let decl = system_decl(&program);
    let runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system builds")
        .with_shared_storage(storage)
        .with_clock(Arc::new(clock.clone()))
        .with_run_record(
            Arc::new(Mutex::new(Vec::new())),
            false,
            Some(CostTracker::new(Some(0.001), 100)),
        );
    let owner = runtime.run_owner().clone();
    let bus = runtime.event_bus().clone();
    // Holds `run_owner.stop` open: the window a due schedule could fire in.
    let held = owner
        .spawn_cleanup(std::future::pending::<()>())
        .expect("cleanup admitted");
    let system = tokio::spawn(async move { runtime.start().await });

    wait_event(&mut events, "worker-boot").await;
    let fired = |tracer: &Tracer| {
        tracer
            .captured_log()
            .iter()
            .filter(|(name, _)| name == "schedule_fired")
            .count()
    };
    assert_eq!(fired(&tracer), 0, "the schedule is not due yet");

    publish(&bus, "Bomb").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        // Sleeping, not yielding: the monitor needs its own tick to see the
        // agent's budget error, and only an idle runtime advances the clock.
        while !owner.is_stopped() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the budget error must stop the run");

    // Due now, and the stop is still waiting: only a running wake service can
    // fire it.
    clock.set(2_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        fired(&tracer),
        0,
        "the wake service fired a schedule after the run was sealed"
    );

    // The stop still ends on its deadline.
    tokio::time::advance(Duration::from_secs(4)).await;
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the stopped system must return")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "expected BudgetExceeded, got {result:?}"
    );
    drop(held);
}

/// Guards: a skipped registry check does not reset the cleanup deadline
/// (#655): the system still ends once its one deadline has passed while
/// another task holds the registry read guard 100 ms in every second.
/// Fails without the correction: a skipped check cleared the deadline, so a
/// held lock every second restarted the wait of #655 forever.
#[tokio::test(start_paused = true)]
async fn skipped_registry_check_does_not_reset_the_cleanup_deadline() {
    let runtime = build_runtime(NORMAL_CLEANUP_SYSTEM, mock_providers(), None, None, None);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    // The only work left once the agent retired, and it never ends.
    let held = owner
        .spawn_cleanup(std::future::pending::<()>())
        .expect("cleanup admitted");
    let lock_holder = tokio::spawn(async move {
        loop {
            let guard = registry.read().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(guard);
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
    });

    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(4), runtime.start())
        .await
        .expect("a skipped registry check reset the cleanup deadline");
    let elapsed = started.elapsed();
    lock_holder.abort();
    assert!(result.is_ok(), "normal system failed: {result:?}");
    assert!(
        elapsed >= SHUTDOWN_JOIN_LIMIT,
        "the system gave up on the cleanup task before its deadline: {elapsed:?}"
    );
    assert!(
        elapsed <= SHUTDOWN_JOIN_LIMIT + Duration::from_millis(500),
        "the system waited past the cleanup deadline: {elapsed:?}"
    );
    assert_eq!(
        owner.cleanup_running(),
        1,
        "the held cleanup task is what the system stopped waiting for"
    );
    drop(held);
}

// ── Correction tests ─────────────────────────────────────────────────────────

fn two_warden_source(alpha_first: bool, retry_terminal: bool) -> String {
    let a_handler = if retry_terminal {
        "  on Boom(n: Number)\n    requires n < 0 on fail: crash\n    say \"a alive\""
    } else {
        "  on Boom(n: Number)\n    result = reason \"bomb budget call\"\n    say result"
    };
    let alpha_extra = if retry_terminal {
        "  max_retries 1 per 10s then escalate\n"
    } else {
        ""
    };
    let alpha = format!(
        "warden alpha\n  manages [a_worker]\n  on crash: restart, self\n  on stuck: nudge, self\n  on hallucination: replace, downstream\n  on contradiction: escalate, self\n  on budget: downgrade, self\n  on timeout: restart, self\n{alpha_extra}"
    );
    let beta = "warden beta\n  manages [b_worker]\n  on crash: restart, self\n  on stuck: nudge, self\n  on hallucination: replace, downstream\n  on contradiction: escalate, self\n  on budget: downgrade, self\n  on timeout: restart, self\n";
    let wardens = if alpha_first {
        format!("{alpha}\n{beta}")
    } else {
        format!("{beta}\n{alpha}")
    };
    format!(
        "use\n  llm.reason\n\nevent Boom\n  n: Number\n\nevent CrashB\n  n: Number\n\nagent a_worker\n  subscribe Boom\n  on start\n    result = reason \"a boot\"\n    say result\n{a_handler}\n\nagent b_worker\n  subscribe CrashB\n  on start\n    result = reason \"b boot\"\n    say result\n  on CrashB(n: Number)\n    requires n < 0 on fail: crash\n    say \"b alive\"\n\n{wardens}\nsystem two\n  use\n    a: a_worker\n    b: b_worker\n"
    )
}

async fn two_wardens_keep_the_terminal_error(retry_terminal: bool, alpha_first: bool) {
    let src = two_warden_source(alpha_first, retry_terminal);
    let (providers, mut events, _release) = gated_providers();
    let tracker = CostTracker::new(Some(0.001), 100);
    let snapshots: forge::runtime::warded::SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let runtime = build_runtime(&src, providers, None, None, Some(tracker))
        .with_shared_warden_snapshots(snapshots.clone());
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let senders = runtime.collect_signal_senders();
    let alpha_tx = senders
        .read()
        .await
        .get("a_worker")
        .cloned()
        .expect("alpha warden signal sender");
    let beta_tx = senders
        .read()
        .await
        .get("b_worker")
        .cloned()
        .expect("beta warden signal sender");

    let system = tokio::spawn(async move { runtime.start().await });
    wait_events(&mut events, &["a-boot", "b-boot"]).await;

    // Hold the bus guard so beta's restart stops the old instance (removing it
    // from the registry) and then blocks before spawning the new one. Hold the
    // snapshot lock so alpha's terminal path seals the owner and then remains
    // in update_shared_snapshot until beta's refusal has finished.
    let bus_guard = bus.write().await;
    let snapshots_guard = snapshots.write().await;
    beta_tx
        .send(AgentSignal::Crash {
            agent_name: "b_worker".to_string(),
        })
        .await
        .expect("beta signal channel open");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !registry.read().await.find_by_name("b_worker").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("beta must stop the old instance before spawning");
    assert!(registry.read().await.find_by_name("b_worker").is_empty());

    if retry_terminal {
        alpha_tx
            .send(AgentSignal::Crash {
                agent_name: "a_worker".to_string(),
            })
            .await
            .expect("alpha signal channel open");
    } else {
        alpha_tx
            .send(AgentSignal::BudgetExceeded {
                agent_name: "a_worker".to_string(),
                detail: "injected terminal budget".to_string(),
            })
            .await
            .expect("alpha signal channel open");
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !owner.is_stopped() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("alpha's terminal error must seal the owner");
    drop(bus_guard);
    // Let beta's spawn refusal finish while alpha is still parked on the
    // snapshot lock, so both warden handles are ready before the monitor reads
    // them in the order the declarations appear.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    drop(snapshots_guard);

    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the system must return the terminal error")
        .expect("system task join");
    if retry_terminal {
        assert!(
            matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
            "alpha first={alpha_first}: expected RetryLimitExceeded, got {result:?}"
        );
    } else {
        assert!(
            matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
            "alpha first={alpha_first}: expected BudgetExceeded, got {result:?}"
        );
    }
}

const RUNTIME_REFUSAL_SYSTEM: &str = r#"use
  llm.reason

event Kill
  n: Number

event Kick
  n: Number

agent a_worker
  subscribe Kill
  on start
    result = reason "a boot"
    say result
  on Kill(n: Number)
    result = reason "bomb budget call"
    say result

agent b_worker
  subscribe Kick
  on start
    result = reason "b boot"
    say result
  on Kick(n: Number)
    result = reason "beta gate call"
    say result
    spawn extra as "e"
    say "spawned"

agent extra
  on start
    say "extra"

warden alpha
  manages [a_worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

warden beta
  manages [b_worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 1 per 10s then escalate

system refusing
  use
    a: a_worker
    b: b_worker
"#;

struct RefusalStopProvider {
    inner: MockProvider,
    events: mpsc::UnboundedSender<String>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl LLMProvider for RefusalStopProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        if prompt.contains("a boot") {
            let _ = self.events.send("a-boot".to_string());
        } else if prompt.contains("b boot") {
            let _ = self.events.send("b-boot".to_string());
        } else if prompt.contains("beta gate call") {
            let _ = self.events.send("beta-gate-entered".to_string());
            let _ = tokio::task::block_in_place(|| {
                self.release
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv()
            });
        } else if prompt.contains("bomb budget call") {
            let mut response = self.inner.complete(req).await?;
            response.cost_usd = 2.0;
            let _ = self.events.send("bomb-called".to_string());
            return Ok(response);
        }
        self.inner.complete(req).await
    }
}

/// Guards: an agent returning `spawn refused` under a stopped owner is the stop,
/// not a crash.
/// Fails without this change: the second warden classifies the refusal as a
/// crash, trips its retry limit and traces a `ward_action`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warden_spawn_refusal_under_a_stopped_owner_is_not_a_crash() {
    let tracer = Tracer::with_capture();
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(RefusalStopProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            events: events_tx,
            release: Mutex::new(release_rx),
        }),
    );
    let snapshots: forge::runtime::warded::SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let runtime = build_runtime(
        RUNTIME_REFUSAL_SYSTEM,
        Arc::new(providers),
        Some(tracer.clone()),
        None,
        Some(CostTracker::new(Some(0.001), 100)),
    )
    .with_shared_warden_snapshots(snapshots.clone());
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    wait_events(&mut events_rx, &["a-boot", "b-boot"]).await;
    publish(&bus, "Kick").await;
    wait_event(&mut events_rx, "beta-gate-entered").await;
    // Hold the snapshot lock so the first warden seals the owner and then
    // blocks before returning its budget error to the system, leaving the
    // second warden running while the refusal is handled.
    let snapshots_guard = snapshots.write().await;
    publish(&bus, "Kill").await;
    wait_event(&mut events_rx, "bomb-called").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !owner.is_stopped() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first warden's budget error must seal the owner");
    release_tx.send(()).expect("release the second agent");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !registry.read().await.find_by_name("b_worker").is_empty() || owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second agent must end on the refused spawn");
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    drop(snapshots_guard);

    let result = tokio::time::timeout(Duration::from_secs(10), system)
        .await
        .expect("the system must return the budget error")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "expected BudgetExceeded, got {result:?}"
    );
    let beta_actions: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, value)| name == "ward_action" && value["warden"] == "beta")
        .collect();
    assert!(
        beta_actions.is_empty(),
        "a refusal under a stopped owner must not trace ward_action: {beta_actions:?}"
    );
}

// Guards: a refused restart in another warden is the stop, not a failure, so
// it cannot replace the terminal typed error from the sealing warden.
// Fails without this change: in the alpha-first order the finished-beta refusal
// is read first and replaces BudgetExceeded / RetryLimitExceeded with FlowError.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_wardens_keep_the_terminal_error_in_both_declaration_orders() {
    for retry_terminal in [false, true] {
        for alpha_first in [false, true] {
            two_wardens_keep_the_terminal_error(retry_terminal, alpha_first).await;
        }
    }
}

// Guards: the first agent's `state` is stored and its provider-backed `on
// start` never runs after a partial-startup error.
// Fails without this change: no — on this schedule the abort can cancel the
// first agent at the gate before the sender drops. The deterministic guard for
// the post-gate stop check is the direct AgentProcess test below.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_startup_with_storage_never_runs_first_agent_on_start() {
    let src = r#"use
  llm.reason

agent first
  memory persistent
    state: Text
  on start
    result = reason "first on start"
    say result

agent second
  on start
    say "second"

system partial_storage
  use
    f: first
    s: second
"#;
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("storage"));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(CountingProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            calls: calls.clone(),
        }),
    );
    let program = parse_program(src);
    let decl = system_decl(&program);
    let config = SystemConfig {
        max_agents: Some(1),
        max_memory_mb: None,
        inbox_capacity: None,
    };
    let runtime = SystemRuntime::new(&decl, &program, Arc::new(providers), None, Some(&config))
        .expect("system builds")
        .with_shared_storage(storage);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("partial startup must return the second agent's error");
    assert!(
        matches!(result, Err(RuntimeError::Unsupported(ref message)) if message.contains("max_agents")),
        "expected the second agent's max_agents error, got {result:?}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.running() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a stopped first agent must not stay running");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the first agent's `on start` handler must never run"
    );
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
}

// Guards: the agent checks the stopped owner right after the start gate wait,
// cleans up, traces the early error exit and returns the refusal without
// running `on start`.
// Fails without this change: the dropped gate reads as open, the mock provider
// is called by `on start`, and `run` returns without the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_owner_refuses_agent_after_the_start_gate() {
    let src = r#"use
  llm.reason

agent first
  memory persistent
    state: Text
  on start
    result = reason "first on start"
    say result
"#;
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("storage"));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(CountingProvider {
            inner: MockProvider::new("mock").with_default("mock response"),
            calls: calls.clone(),
        }),
    );
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let mut process = AgentProcess::new(
        decl,
        None,
        Arc::new(providers),
        Some(tracer.clone()),
        program,
        Some(storage),
        None,
        None,
    )
    .with_start_gate(gate_rx)
    .with_run_owner(owner.clone());
    process.arm_for_run();
    owner.seal();
    drop(gate_tx);

    let result = process.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "spawn refused: the run is stopping"),
        "expected the stopped-run refusal, got {result:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the mock provider must not be called after the stop"
    );
    let traced_error = tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "AgentShutdown" && value["reason"] == "error");
    assert!(
        traced_error,
        "the early exit must trace AgentShutdown with reason error"
    );
}

// Guards: a finished unsupervised agent is forgotten on the owner while the
// system keeps running.
// Fails without this change: the monitor unregisters it but leaves its id in
// `owner.owned_instances()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_unsupervised_agent_is_forgotten_while_system_runs() {
    let src = r#"use
  llm.reason

event Idle
  n: Number

agent first
  on start
    result = reason "first boot"
    say "first-done"

agent keeper
  subscribe Idle
  on Idle(n: Number)
    say "keeper-idle"
    retire

system finishing
  use
    f: first
    k: keeper
"#;
    let (providers, mut events, release) = gated_providers();
    let runtime = build_runtime(src, providers, None, None, None);
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();

    let mut system = tokio::spawn(async move { runtime.start().await });
    wait_event(&mut events, "first-boot").await;
    let first_id = registry.read().await.find_by_name("first")[0].instance_id;
    assert!(owner.owned_instances().contains(&first_id));
    release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.owned_instances().contains(&first_id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the finished first agent must be forgotten on the owner");
    assert!(!owner.owned_instances().contains(&first_id));
    assert!(
        !system.is_finished(),
        "the keeper must keep the system running for this check"
    );

    publish(&bus, "Idle").await;
    let result = tokio::time::timeout(Duration::from_secs(5), &mut system)
        .await
        .expect("system must finish after the keeper retires")
        .expect("system task join");
    assert!(result.is_ok(), "system failed: {result:?}");
}

static CWD_LOCK: Mutex<()> = Mutex::new(());
static NEXT_TEMP_REPO: AtomicUsize = AtomicUsize::new(0);

struct TempRepo {
    path: PathBuf,
    old_cwd: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

impl TempRepo {
    fn new() -> Self {
        let lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cwd = std::env::current_dir().expect("current directory");
        let id = NEXT_TEMP_REPO.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("forge-640-worktree-{}-{}", std::process::id(), id));
        std::fs::create_dir_all(&raw).expect("create temp repo dir");
        let path = std::fs::canonicalize(&raw).expect("canonicalize temp repo dir");
        std::env::set_current_dir(&path).expect("enter temp repo dir");
        let repo = Self {
            path,
            old_cwd,
            _lock: lock,
        };
        run_git(&repo.path, &["init", "-q"]);
        run_git(
            &repo.path,
            &["config", "user.email", "forge-test@example.invalid"],
        );
        run_git(&repo.path, &["config", "user.name", "forge test"]);
        std::fs::write(repo.path.join("seed.txt"), "seed\n").expect("write seed file");
        run_git(&repo.path, &["add", "seed.txt"]);
        run_git(&repo.path, &["commit", "-q", "-m", "seed"]);
        repo
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.old_cwd);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// Guards: normal completion waits for the owner-tracked cleanup task that
// removes a detached agent's worktree, so `start()` returns with the directory
// already gone.
// Fails without this change: the done predicate can become true while the
// worktree removal cleanup task is still running, so `start()` can return
// before the directory is removed (and `cleanup_running()` is non-zero).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_completion_waits_for_worktree_cleanup() {
    let repo = TempRepo::new();
    let branch = "feature/640-normal-cleanup";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(
        !worktree.exists(),
        "the worktree must not exist before the run"
    );
    let src = r#"use
  llm.reason

agent child
  on start
    say "child-done"

agent parent
  on start
    spawn child as "c"
      isolate worktree "feature/640-normal-cleanup"

system cleanup
  use
    p: parent
"#;
    let runtime = build_runtime(src, mock_providers(), None, None, None);
    let owner = runtime.run_owner().clone();
    let result = tokio::time::timeout(Duration::from_secs(15), runtime.start())
        .await
        .expect("normal completion timed out");
    assert!(result.is_ok(), "normal system run failed: {result:?}");
    assert_eq!(
        owner.cleanup_running(),
        0,
        "start() must not return while owner cleanup is still running"
    );
    assert!(
        !worktree.exists(),
        "start() returned before removing {}",
        worktree.display()
    );
}

const OWNER_ISOLATION_SYSTEM: &str = r#"use
  llm.reason

agent worker
  on start
    retire

system isolated
  use
    w: worker
"#;

/// Guards: `build_system_runtime` leaves the system run owner separate from
/// the executor's owner. Fails if a server/system runtime built from an
/// executor shares and then seals that owner when stopping, refusing later
/// endpoint work.
#[test]
fn build_system_runtime_does_not_share_the_executor_run_owner() {
    let program = parse_program(OWNER_ISOLATION_SYSTEM);
    let executor_owner = RunOwner::new();
    let executor =
        TaskExecutor::new(program, mock_providers(), None).with_run_owner(executor_owner.clone());
    let runtime = executor
        .build_system_runtime()
        .expect("system builds")
        .expect("system is declared");
    let system_owner = runtime.run_owner().clone();

    system_owner.seal();

    assert!(system_owner.is_stopped());
    assert!(
        !executor_owner.is_stopped(),
        "build_system_runtime shared the executor's run owner with the system"
    );
}

const SYSTEM_ENTRY_TERMINAL_ERROR: &str = r#"use
  llm.reason

agent worker
  on start
    result = reason "bomb budget call"
    say result

system entry_failure
  use
    w: worker
"#;

/// Guards: `TaskExecutor::run` gives its owner to a system entry point, so a
/// terminal system error stops the owner the caller supplied. Fails without
/// that wiring in `run()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_entry_run_stops_the_given_owner_on_terminal_error() {
    let (providers, _events, _release) = gated_providers();
    let tracker = CostTracker::new(Some(0.001), 100);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(parse_program(SYSTEM_ENTRY_TERMINAL_ERROR), providers, None)
        .with_cost_tracker(tracker)
        .with_run_owner(owner.clone());

    let result = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the system run must end");

    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "expected BudgetExceeded, got {result:?}"
    );
    assert!(
        owner.is_stopped(),
        "the given run owner must be stopped after a terminal system error"
    );
}

// ── Normal completion bounds the cleanup wait (#655) ─────────────────────────

const NORMAL_CLEANUP_SYSTEM: &str = r#"use
  llm.reason

agent eater
  on start
    say "eater-bound"
    retire

system cleanup_bound
  use
    e: eater
"#;

/// Guards: normal completion of a system bounds its wait for the owner's
/// cleanup tasks with one deadline, and reports what is still running.
/// Fails without this change (#655): `start()` waits for the cleanup task with
/// no bound and never returns.
#[tokio::test(start_paused = true)]
async fn system_normal_completion_bounds_the_cleanup_wait() {
    let tracer = Tracer::with_capture();
    let runtime = build_runtime(
        NORMAL_CLEANUP_SYSTEM,
        mock_providers(),
        Some(tracer),
        None,
        None,
    );
    let owner = runtime.run_owner().clone();
    // The only work left once the agent retired, and it never ends.
    let held = owner
        .spawn_cleanup(std::future::pending::<()>())
        .expect("cleanup admitted");

    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(10), runtime.start())
        .await
        .expect("the bounded cleanup wait must end the system");
    let elapsed = started.elapsed();
    assert!(result.is_ok(), "normal system failed: {result:?}");
    assert!(
        elapsed >= SHUTDOWN_JOIN_LIMIT,
        "the system gave up on the cleanup task before its deadline: {elapsed:?}"
    );
    assert_eq!(
        owner.cleanup_running(),
        1,
        "the held cleanup task is what the system stopped waiting for"
    );
    drop(held);
}
