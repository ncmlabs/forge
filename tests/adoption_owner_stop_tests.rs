// Cross-slice acceptance suite for run ownership (#613, #641).
// MockProvider only; synchronization uses channels, Notify, paused time and
// current-thread scheduling. No sleeps order events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{
    AgentDecl, DurationUnit, Program, ScheduleField, ScheduleMode, Span, Spanned, SystemDecl,
    TopLevel, WhenExpr,
};
use forge::config::ForgeConfig;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::clock::MockClock;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::http_server::ForgeServer;
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::{ForgeStorage, ScheduleStatus, SharedStorage};
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::RunOwner;
use forge::runtime::wake_service::{
    FireOutcome, ScheduleRegistration, WakeService, WakeServiceConfig,
};
use forge::runtime::warded::AgentBlueprint;
use forge::runtime::webhook_driver::{WebhookDriver, WebhookRegistration};
use forge::runtime::webhook_rate_limiter::WebhookRateLimiter;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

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

fn agent_decl(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("source must declare the agent")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn priced_providers() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_cost(Some(2.0), Some(2.0))),
    );
    Arc::new(registry)
}

fn blueprint_from(
    program: &Program,
    agent: &str,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
) -> AgentBlueprint {
    AgentBlueprint {
        decl: agent_decl(program, agent),
        states: None,
        program: program.clone(),
        registry: providers,
        tracer: Some(tracer.clone()),
        skill_executor: None,
        shared_knowledge_store: None,
    }
}

fn sp<T>(node: T) -> Spanned<T> {
    Spanned {
        node,
        span: Span { start: 0, end: 0 },
    }
}

fn schedule_every(name: &str, mode: ScheduleMode, emit: Option<&str>) -> ScheduleField {
    ScheduleField {
        name: sp(name.to_string()),
        when: Some(sp(WhenExpr::Every(forge::ast::Duration {
            value: 30,
            unit: DurationUnit::Seconds,
        }))),
        mode: Some(sp(mode)),
        prompt: None,
        emit: emit.map(|e| sp(e.to_string())),
        precision: None,
        duplicates: Vec::new(),
    }
}

fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = ForgeStorage::open(&dir.path().join("owner.redb")).expect("open storage");
    (dir, Arc::new(storage))
}

fn noop_budget() -> forge::runtime::wake_service::BudgetQuery {
    Arc::new(|_| None)
}

async fn publish(bus: &SharedEventBus, event_name: &str) -> usize {
    let mut fields = HashMap::new();
    fields.insert(
        "n".to_string(),
        ConfidentValue::deterministic(Value::Number(1.0)),
    );
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    })
}

async fn recv_prompt(rx: &mut mpsc::UnboundedReceiver<String>, needle: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let prompt = rx.recv().await.expect("provider channel closed");
            if prompt.contains(needle) {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for provider prompt containing {needle:?}"));
}

// ── (1) wake-created agent crossing the budget stops the run ────────────────

const WAKE_BUDGET_SRC: &str = r#"use
  llm.reason

event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    result = reason "wake budget call"
    say result
    retire

agent sibling
  subscribe Idle
  on Idle(n: Number)
    say "idle"

system wake_budget_owner
  use
    s: sibling
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_created_budget_error_stops_run_with_no_owned_instance_or_subscription() {
    let program = parse_program(WAKE_BUDGET_SRC);
    let system = system_decl(&program);
    let providers = priced_providers();
    let tracer = Tracer::with_capture();
    let tracker = CostTracker::new(Some(0.001), 100);
    let runtime = SystemRuntime::new(
        &system,
        &program,
        providers.clone(),
        Some(tracer.clone()),
        None,
    )
    .expect("system builds")
    .with_run_record(
        Arc::new(Mutex::new(Vec::new())),
        false,
        Some(tracker.clone()),
    );
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let owner = runtime.run_owner().clone();
    let blueprint = blueprint_from(&program, "worker", providers, &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("w".to_string(), blueprint)])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner.clone())
        .with_cost_tracker(tracker),
    );

    let system_task = tokio::spawn(async move { runtime.start().await });
    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake creates worker");
    assert!(!handle.was_already_live);
    assert!(owner.owned_instances().contains(&handle.instance_id));
    assert_eq!(bus.read().await.subscriber_count("Wake"), 1);
    assert_eq!(publish(&bus, "Wake").await, 1);

    let result = tokio::time::timeout(Duration::from_secs(5), system_task)
        .await
        .expect("system must return the wake budget error")
        .expect("system join")
        .expect_err("wake budget error must fail the run");
    assert!(matches!(result, RuntimeError::BudgetExceeded { .. }));
    assert!(
        registry.read().await.get(&handle.instance_id).is_none(),
        "owned instance must be unregistered"
    );
    assert!(!owner.owned_instances().contains(&handle.instance_id));
    assert_eq!(
        bus.read().await.subscriber_count("Wake"),
        0,
        "owned subscription must be gone"
    );
}

// ── (3) a wake-created handler is cancelled by an outside terminal error ────

const WAKE_CANCELLED_SRC: &str = r#"use
  llm.reason

event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    result = reason "wake gated call"
    say "wake-result"
    retire

agent bomb
  on start
    result = reason "bomb start gate"
    say result

system wake_cancel_owner
  use
    b: bomb
"#;

struct DropSignal {
    tx: mpsc::UnboundedSender<()>,
    armed: bool,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(());
        }
    }
}

struct WakeDropProvider {
    inner: MockProvider,
    entered: mpsc::UnboundedSender<String>,
    dropped: mpsc::UnboundedSender<()>,
    bomb_gate: Arc<Notify>,
    wake_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for WakeDropProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        let _ = self.entered.send(prompt.clone());
        if prompt.contains("wake gated call") {
            let mut signal = DropSignal {
                tx: self.dropped.clone(),
                armed: true,
            };
            self.wake_release.notified().await;
            signal.armed = false;
        } else {
            assert!(
                prompt.contains("bomb start gate"),
                "unexpected prompt: {prompt}"
            );
            self.bomb_gate.notified().await;
        }
        self.inner.complete(req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outside_terminal_error_drops_held_wake_handler_before_run_returns() {
    let program = parse_program(WAKE_CANCELLED_SRC);
    let system = system_decl(&program);
    let tracer = Tracer::with_capture();
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel();
    let bomb_gate = Arc::new(Notify::new());
    let wake_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(WakeDropProvider {
            inner: MockProvider::new("mock").with_cost(Some(2.0), Some(2.0)),
            entered: entered_tx,
            dropped: dropped_tx,
            bomb_gate: bomb_gate.clone(),
            wake_release: wake_release.clone(),
        }),
    );
    let providers = Arc::new(providers);
    let tracker = CostTracker::new(Some(0.001), 100);
    let runtime = SystemRuntime::new(
        &system,
        &program,
        providers.clone(),
        Some(tracer.clone()),
        None,
    )
    .expect("system builds")
    .with_run_record(
        Arc::new(Mutex::new(Vec::new())),
        false,
        Some(tracker.clone()),
    );
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let owner = runtime.run_owner().clone();
    let blueprint = blueprint_from(&program, "worker", providers, &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("w".to_string(), blueprint)])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner.clone())
        .with_cost_tracker(tracker),
    );

    let system_task = tokio::spawn(async move { runtime.start().await });
    recv_prompt(&mut entered_rx, "bomb start gate").await;

    let handle = lifecycle
        .rehydrate_or_spawn("w")
        .await
        .expect("wake creates worker");
    assert_eq!(publish(&bus, "Wake").await, 1);
    recv_prompt(&mut entered_rx, "wake gated call").await;

    bomb_gate.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), system_task)
        .await
        .expect("system returns after the outside terminal error")
        .expect("system join")
        .expect_err("bomb budget error must fail the run");
    assert!(matches!(result, RuntimeError::BudgetExceeded { .. }));
    assert!(
        dropped_rx.try_recv().is_ok(),
        "the held wake handler future must be dropped before the run returns"
    );
    assert!(registry.read().await.get(&handle.instance_id).is_none());
    assert_eq!(bus.read().await.subscriber_count("Wake"), 0);
    drop(wake_release);
}

// ── (3) late schedule fires publish nothing ─────────────────────────────────

const WAKE_AGENT_SRC: &str = r#"event WakeDue
  n: Number

agent worker
  subscribe WakeDue
  on WakeDue(n: Number)
    say "woke"
"#;

#[tokio::test(flavor = "current_thread")]
async fn aborted_wake_cleanup_defers_unregister_and_forget_to_cleanup_task() {
    let program = parse_program(WAKE_AGENT_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let blueprint = blueprint_from(&program, "worker", mock_providers(), &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
            registry.clone(),
            bus,
            None,
            None,
        )
        .with_run_owner(owner.clone()),
    );
    let handle = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("wake creates worker");
    let instance_id = handle.instance_id;
    assert!(owner.owned_instances().contains(&instance_id));

    let aborted = registry.write().await.abort_detached();
    assert_eq!(aborted.len(), 1);
    let guard = registry.read().await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        owner.owned_instances().contains(&instance_id),
        "the id must stay owned while cleanup is blocked on the registry"
    );
    assert_eq!(
        owner.cleanup_running(),
        1,
        "cleanup must be a tracked owner cleanup task"
    );
    drop(guard);
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(registry.read().await.get(&instance_id).is_none());
    assert!(!owner.owned_instances().contains(&instance_id));
    assert_eq!(owner.cleanup_running(), 0);
    for handle in aborted {
        let _ = handle.await;
    }
}

/// Guards: the cleanup guard's deferred task does not forget an instance once
/// the owner is stopped; the owned id stays for the owner's stop to report.
/// Fails without this change: the deferred cleanup task forgets the instance
/// even though the owner is stopped, so `pending_cleanup()` drops to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_owner_keeps_instance_owned_when_deferred_cleanup_runs() {
    let program = parse_program(WAKE_AGENT_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let blueprint = blueprint_from(&program, "worker", mock_providers(), &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
            registry.clone(),
            bus,
            None,
            None,
        )
        .with_run_owner(owner.clone()),
    );
    let handle = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("wake creates worker");
    let instance_id = handle.instance_id;
    assert!(owner.owned_instances().contains(&instance_id));

    // Hold the registry write guard so the aborted task's drop guard cannot
    // unregister directly and must defer to an owner cleanup task.
    let mut registry_guard = registry.write().await;
    let aborted = registry_guard.abort_detached();
    assert_eq!(aborted.len(), 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.cleanup_running() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deferred cleanup task must be admitted");
    owner.seal();
    drop(registry_guard);

    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.cleanup_running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deferred cleanup must finish");
    assert!(
        registry.read().await.get(&instance_id).is_none(),
        "the deferred cleanup must still unregister the instance"
    );
    assert_eq!(
        owner.pending_cleanup(),
        1,
        "a stopped owner's cleanup must leave the id for its stop to report"
    );
    for handle in aborted {
        let _ = handle.await;
    }
    let outstanding = owner.stop(&registry, None, Duration::from_secs(1)).await;
    assert_eq!(outstanding, 0);
}

async fn late_schedule_fire_publishes_nothing(mode: ScheduleMode) {
    let clock = MockClock::new(0);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (_dir, storage) = temp_storage();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let program = parse_program(WAKE_AGENT_SRC);
    let blueprint = blueprint_from(&program, "worker", mock_providers(), &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner.clone()),
    );
    if matches!(mode, ScheduleMode::Wake) {
        let handle = lifecycle
            .rehydrate_or_spawn("worker")
            .await
            .expect("rehydrated agent");
        assert!(!handle.was_already_live);
    }
    let (schedule_name, event_name) = match mode {
        ScheduleMode::Spawn => ("late_spawn", "late_spawn"),
        ScheduleMode::Wake => ("late_wake", "WakeDue"),
    };
    let mut rx = bus.write().await.subscribe(event_name, "foreign", None);
    let registration = ScheduleRegistration {
        agent: "worker".to_string(),
        schedule: schedule_every(
            schedule_name,
            mode,
            if matches!(mode, ScheduleMode::Wake) {
                Some("WakeDue")
            } else {
                None
            },
        ),
    };
    let service = Arc::new(
        WakeService::new(
            vec![registration.clone()],
            bus.clone(),
            storage.clone(),
            Arc::new(clock.clone()),
            tracer,
            noop_budget(),
            WakeServiceConfig {
                instance_id: "test-instance".into(),
                tick_interval: Duration::from_millis(50),
                claim_ttl: Duration::from_secs(60),
                catchup_stagger: Duration::from_secs(5),
                max_consecutive_errors: 3,
            },
        )
        .with_lifecycle(lifecycle),
    );
    service.reconcile().expect("reconcile");
    clock.set(60_000);

    let bus_guard = bus.write().await;
    let fire_task = tokio::spawn({
        let service = service.clone();
        let registration = registration.clone();
        async move { service.fire_once(&registration).await }
    });
    tokio::task::yield_now().await;
    let stop_task = tokio::spawn({
        let owner = owner.clone();
        let registry = registry.clone();
        let bus = bus.clone();
        async move {
            owner
                .stop(&registry, Some(&bus), Duration::from_secs(1))
                .await
        }
    });
    tokio::task::yield_now().await;
    drop(bus_guard);

    let outcome = tokio::time::timeout(Duration::from_secs(5), fire_task)
        .await
        .expect("fire task")
        .expect("fire join")
        .expect("fire result");
    assert_eq!(outcome, FireOutcome::NoSubscribers);
    let outstanding = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("stop task")
        .expect("stop join");
    assert_eq!(outstanding, 0);
    assert!(
        rx.try_recv().is_err(),
        "a stopped run's late schedule fire must publish nothing"
    );

    // A skipped late fire is counted exactly like a refused wake rehydrate:
    // zero deliveries, one error, next fire advanced.
    let state = storage
        .get_schedule_state("worker", schedule_name)
        .unwrap()
        .unwrap();
    assert_eq!(state.last_status, ScheduleStatus::Error);
    assert_eq!(state.consecutive_errors, 1);
    assert!(state.next_run_at_ms > 60_000);
}

#[tokio::test]
async fn late_schedule_spawn_publishes_nothing_after_stop() {
    late_schedule_fire_publishes_nothing(ScheduleMode::Spawn).await;
}

#[tokio::test]
async fn late_schedule_wake_publishes_nothing_after_stop() {
    late_schedule_fire_publishes_nothing(ScheduleMode::Wake).await;
}

// ── concurrent wake admissions under lock contention ────────────────────────

const TWO_WAKE_AGENTS_SRC: &str = r#"event WakeDue
  n: Number

agent alpha
  subscribe WakeDue
  on WakeDue(n: Number)
    say "alpha"

agent beta
  subscribe WakeDue
  on WakeDue(n: Number)
    say "beta"
"#;

fn two_wake_agents_lifecycle() -> (Arc<AgentLifecycle>, SharedEventBus, SharedInstanceRegistry) {
    let program = parse_program(TWO_WAKE_AGENTS_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let providers = mock_providers();
    let mut blueprints = HashMap::new();
    for agent in ["alpha", "beta"] {
        blueprints.insert(
            agent.to_string(),
            blueprint_from(&program, agent, providers.clone(), &tracer),
        );
    }
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(blueprints),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner),
    );
    (lifecycle, bus, registry)
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_rehydrates_both_admitted_after_bus_contention() {
    let (lifecycle, bus, _registry) = two_wake_agents_lifecycle();
    let bus_guard = bus.write().await;
    let first_task = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("alpha").await }
    });
    let second_task = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("beta").await }
    });
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    drop(bus_guard);

    let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
        let (first, second) = tokio::join!(first_task, second_task);
        (first.expect("first join"), second.expect("second join"))
    })
    .await
    .expect("both concurrent rehydrations must be admitted");
    assert!(first.is_ok(), "alpha rehydrate failed: {first:?}");
    assert!(second.is_ok(), "beta rehydrate failed: {second:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_rehydrates_both_admitted_after_registry_contention() {
    let (lifecycle, _bus, registry) = two_wake_agents_lifecycle();
    let registry_guard = registry.read().await;
    let first_task = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("alpha").await }
    });
    let second_task = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("beta").await }
    });
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    drop(registry_guard);

    let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
        let (first, second) = tokio::join!(first_task, second_task);
        (first.expect("first join"), second.expect("second join"))
    })
    .await
    .expect("both concurrent rehydrations must be admitted");
    assert!(first.is_ok(), "alpha rehydrate failed: {first:?}");
    assert!(second.is_ok(), "beta rehydrate failed: {second:?}");
}

/// Guards: wake admissions are serialised through the lifecycle's admission
/// mutex, so concurrent admissions cannot livelock re-trying the alternating
/// registry/bus lock order across threads.
/// Fails without this change: sixteen concurrent admissions under continuous
/// bus and registry contention can spin without all completing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_wake_admissions_do_not_livelock_under_lock_contention() {
    let mut src = String::from("event WakeDue\n  n: Number\n\n");
    for i in 0..16 {
        src.push_str(&format!(
            "agent a{i}\n  subscribe WakeDue\n  on WakeDue(n: Number)\n    say \"a{i}\"\n\n"
        ));
    }
    let program = parse_program(&src);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let providers = mock_providers();
    let mut blueprints = HashMap::new();
    for i in 0..16 {
        let name = format!("a{i}");
        blueprints.insert(
            name.clone(),
            blueprint_from(&program, &name, providers.clone(), &tracer),
        );
    }
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(blueprints),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let contention = tokio::spawn({
        let bus = bus.clone();
        let registry = registry.clone();
        let stop = stop.clone();
        async move {
            while !stop.load(Ordering::SeqCst) {
                let bus_guard = bus.write().await;
                let registry_guard = registry.read().await;
                tokio::task::yield_now().await;
                drop(registry_guard);
                drop(bus_guard);
            }
        }
    });

    let mut tasks = Vec::new();
    for i in 0..16 {
        let lifecycle = lifecycle.clone();
        let name = format!("a{i}");
        tasks.push(tokio::spawn(async move {
            lifecycle.rehydrate_or_spawn(&name).await
        }));
    }
    let results = tokio::time::timeout(Duration::from_secs(5), async {
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.expect("admission task join"));
        }
        results
    })
    .await
    .expect("concurrent wake admissions must not livelock");
    stop.store(true, Ordering::SeqCst);
    contention.await.expect("contention task join");
    for result in results {
        assert!(result.is_ok(), "wake admission failed: {result:?}");
    }
}

// ── (3) late webhook wakes publish nothing and answer 503 ──────────────────

const WEBHOOK_AGENT_SRC: &str = r#"event WebhookEvent
  n: Number

agent worker
  subscribe WebhookEvent
  on WebhookEvent(n: Number)
    say "woke"
"#;

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn late_webhook_wake_is_refused(mode: ScheduleMode) {
    let program = parse_program(WEBHOOK_AGENT_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let blueprint = blueprint_from(&program, "worker", mock_providers(), &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner.clone()),
    );
    if matches!(mode, ScheduleMode::Wake) {
        let handle = lifecycle
            .rehydrate_or_spawn("worker")
            .await
            .expect("rehydrated agent");
        assert!(!handle.was_already_live);
    }
    let mut foreign_rx = bus.write().await.subscribe("WebhookEvent", "foreign", None);

    let (_dir, storage) = temp_storage();
    storage
        .upsert_wake_secret("worker", "trigger", "test-secret")
        .expect("wake secret");
    let driver = WebhookDriver::new(vec![WebhookRegistration {
        agent: "worker".to_string(),
        trigger: "trigger".to_string(),
        mode,
        emit_event: "WebhookEvent".to_string(),
    }]);
    let empty = Program {
        boundary: None,
        items: Vec::new(),
    };
    let executor = TaskExecutor::new(empty, mock_providers(), None);
    let (events_tx, mut events_rx) = tokio::sync::broadcast::channel::<String>(64);
    let server = ForgeServer::new(executor, None)
        .with_events_tx(events_tx)
        .with_event_bus(bus.clone())
        .with_webhook_driver(Arc::new(driver))
        .with_wake_storage(storage)
        .with_agent_lifecycle(lifecycle)
        .with_webhook_rate_limiter(Arc::new(WebhookRateLimiter::default_for_webhooks()));

    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel::<()>();
    let router = server.build_router().layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let entered = entered_tx.clone();
            async move {
                let _ = entered.send(());
                next.run(req).await
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let body = b"{}";
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let url = format!("http://127.0.0.1:{port}/wake/worker/trigger");
    let bus_guard = bus.write().await;
    let request_task = tokio::spawn(async move {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(url)
            .header("content-type", "application/json")
            .header("x-hub-signature-256", signature)
            .body(body.to_vec())
            .send()
            .await
            .expect("webhook request");
        response.status().as_u16()
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("handler must start")
        .expect("handler entry channel");

    let stop_task = tokio::spawn({
        let owner = owner.clone();
        let registry = registry.clone();
        let bus = bus.clone();
        async move {
            owner
                .stop(&registry, Some(&bus), Duration::from_secs(1))
                .await
        }
    });
    tokio::task::yield_now().await;
    drop(bus_guard);

    let status = tokio::time::timeout(Duration::from_secs(5), request_task)
        .await
        .expect("webhook response")
        .expect("request join");
    assert_eq!(status, 503);
    let outstanding = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("stop task")
        .expect("stop join");
    assert_eq!(outstanding, 0);
    assert!(
        foreign_rx.try_recv().is_err(),
        "a stopped run's late webhook must publish nothing"
    );
    assert!(
        events_rx.try_recv().is_err(),
        "a refused webhook must trace no webhook_received event"
    );
}

#[tokio::test]
async fn late_webhook_spawn_answers_503_and_publishes_nothing() {
    late_webhook_wake_is_refused(ScheduleMode::Spawn).await;
}

#[tokio::test]
async fn late_webhook_wake_answers_503_and_publishes_nothing() {
    late_webhook_wake_is_refused(ScheduleMode::Wake).await;
}

// ── (4) unowned work survives a stop ────────────────────────────────────────

#[tokio::test]
async fn unowned_instance_and_subscriber_survive_stop_and_receive_events() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(None);
    let first = RunOwner::new();
    let second = RunOwner::new();
    let owned_id = registry.write().await.register("owned_agent", None);
    let foreign_id = registry.write().await.register("foreign_agent", None);
    assert!(first.own_instance(owned_id));
    assert!(second.own_instance(foreign_id));
    let (owned_tx, mut owned_rx) = mpsc::channel(4);
    let (foreign_tx, mut foreign_rx) = mpsc::channel(4);
    {
        let mut bus_guard = bus.write().await;
        bus_guard.subscribe_instance_into("Ping", "owned_agent", owned_id, None, owned_tx);
        bus_guard.subscribe_instance_into("Ping", "foreign_agent", foreign_id, None, foreign_tx);
    }

    let outstanding = first
        .stop(&registry, Some(&bus), Duration::from_secs(1))
        .await;
    assert_eq!(outstanding, 0);
    assert!(first.owned_instances().is_empty());
    assert_eq!(second.owned_instances(), vec![foreign_id]);
    {
        let reg = registry.read().await;
        assert!(reg.get(&owned_id).is_none());
        assert!(reg.get(&foreign_id).is_some());
    }
    assert_eq!(publish(&bus, "Ping").await, 1);
    assert_eq!(
        foreign_rx.recv().await.expect("foreign event").event_name,
        "Ping"
    );
    assert!(owned_rx.try_recv().is_err());
}

// ── (4) foreign owner's work survives a system stop on shared infrastructure ─

const SHARED_SYSTEM_SRC: &str = r#"use
  llm.reason

event Ping
  n: Number

agent foreign_worker
  subscribe Ping
  on Ping(n: Number)
    say "foreign"

agent bomb
  on start
    result = reason "system bomb"
    say result

system shared_owner_stop
  use
    b: bomb
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_budget_stop_spares_foreign_owner_instance_and_subscriber() {
    let program = parse_program(SHARED_SYSTEM_SRC);
    let system = system_decl(&program);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let foreign_owner = RunOwner::new();
    let providers = priced_providers();
    let foreign_blueprint = blueprint_from(&program, "foreign_worker", providers.clone(), &tracer);
    let foreign_lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([(
                "foreign_worker".to_string(),
                foreign_blueprint,
            )])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(foreign_owner.clone()),
    );
    let foreign_handle = foreign_lifecycle
        .rehydrate_or_spawn("foreign_worker")
        .await
        .expect("foreign instance starts");
    assert!(foreign_owner
        .owned_instances()
        .contains(&foreign_handle.instance_id));
    assert_eq!(bus.read().await.subscriber_count("Ping"), 1);

    let tracker = CostTracker::new(Some(0.001), 100);
    let runtime = SystemRuntime::new(&system, &program, providers, Some(tracer), None)
        .expect("system builds")
        .with_shared_infrastructure(bus.clone(), registry.clone())
        .with_run_record(Arc::new(Mutex::new(Vec::new())), false, Some(tracker));
    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system returns its budget error")
        .expect_err("system budget error must fail the run");
    assert!(matches!(result, RuntimeError::BudgetExceeded { .. }));

    assert!(
        registry
            .read()
            .await
            .get(&foreign_handle.instance_id)
            .is_some(),
        "foreign instance must stay registered"
    );
    assert!(foreign_owner
        .owned_instances()
        .contains(&foreign_handle.instance_id));
    assert_eq!(registry.write().await.detached_running(), 1);
    assert_eq!(
        publish(&bus, "Ping").await,
        1,
        "foreign subscriber must still receive events"
    );
    assert_eq!(bus.read().await.subscriber_count("Ping"), 1);
}

// ── (4) two owners sharing one registry and one run's later spawns ──────────

const RUN1_BOMB_SRC: &str = r#"use
  llm.reason

fn main
  result = reason "run1 bomb"
  say result
"#;

const RUN2_SRC: &str = r#"use
  llm.reason

agent first_child
  on start
    result = reason "child a probe"
    say "a-finished"
    give "a"

agent second_child
  on start
    result = reason "child b probe"
    say "b-finished"
    give "b"

agent Parent
  on start
    spawn first_child as "a"
    result = reason "body gate"
    spawn second_child as "b"
    say "body-finished"

fn main
  spawn Parent as "p"
"#;

struct GatedMock {
    inner: MockProvider,
    gates: Vec<(&'static str, Arc<Notify>)>,
    entered: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl LLMProvider for GatedMock {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        let _ = self.entered.send(prompt.clone());
        if let Some((_, gate)) = self
            .gates
            .iter()
            .find(|(pattern, _)| prompt.contains(*pattern))
        {
            gate.notified().await;
        }
        self.inner.complete(req).await
    }
}

fn gated_providers(
    gates: Vec<(&'static str, Arc<Notify>)>,
) -> (Arc<ProviderRegistry>, mpsc::UnboundedReceiver<String>) {
    let (entered_tx, entered_rx) = mpsc::unbounded_channel();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(GatedMock {
            inner: MockProvider::new("mock"),
            gates,
            entered: entered_tx,
        }),
    );
    (Arc::new(registry), entered_rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_one_run_leaves_another_runs_detached_child_running_and_tracked() {
    let shared_registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));

    let owner1 = RunOwner::new();
    let run1 = TaskExecutor::new(parse_program(RUN1_BOMB_SRC), priced_providers(), None)
        .with_instance_registry(shared_registry.clone())
        .with_run_owner(owner1.clone())
        .with_cost_tracker(CostTracker::new(Some(0.001), 100));

    let child_a_gate = Arc::new(Notify::new());
    let body_gate = Arc::new(Notify::new());
    let child_b_gate = Arc::new(Notify::new());
    let (providers, mut entered) = gated_providers(vec![
        ("child a probe", child_a_gate.clone()),
        ("body gate", body_gate.clone()),
        ("child b probe", child_b_gate.clone()),
    ]);
    let owner2 = RunOwner::new();
    let run2 = TaskExecutor::new(parse_program(RUN2_SRC), providers, None)
        .with_stdout_echo(false)
        .with_instance_registry(shared_registry.clone())
        .with_run_owner(owner2.clone());
    let run2_task = tokio::spawn({
        let runner = run2.clone();
        async move { runner.run().await }
    });

    recv_prompt(&mut entered, "child a probe").await;
    assert_eq!(owner2.running(), 1);
    assert_eq!(
        shared_registry
            .read()
            .await
            .find_by_name("first_child")
            .len(),
        1
    );
    assert_eq!(shared_registry.write().await.detached_running(), 1);

    let result1 = run1.run().await.expect_err("run1 must fail its budget");
    assert!(matches!(result1, RuntimeError::BudgetExceeded { .. }));
    assert!(owner1.is_stopped());
    assert!(!owner2.is_stopped());
    assert_eq!(
        shared_registry
            .read()
            .await
            .find_by_name("first_child")
            .len(),
        1
    );
    assert_eq!(shared_registry.write().await.detached_running(), 1);

    body_gate.notify_one();
    recv_prompt(&mut entered, "child b probe").await;
    assert_eq!(owner2.running(), 2);
    assert_eq!(shared_registry.write().await.detached_running(), 2);
    assert!(
        !run2_task.is_finished(),
        "run2 must still wait for its tracked children"
    );

    child_a_gate.notify_one();
    child_b_gate.notify_one();
    let result2 = tokio::time::timeout(Duration::from_secs(5), run2_task)
        .await
        .expect("run2 returns")
        .expect("run2 join");
    assert!(result2.is_ok(), "run2 failed: {result2:?}");
    assert_eq!(owner2.running(), 0);
    let outputs = run2.outputs();
    for line in ["a-finished", "b-finished", "body-finished"] {
        assert!(
            outputs.iter().any(|out| out == line),
            "missing output {line:?}: {outputs:?}"
        );
    }
}

// ── (8) stop reports a task inside a synchronous call as outstanding ────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_returns_at_deadline_and_reports_sync_blocked_task_outstanding() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let handle = owner
        .try_spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        })
        .expect("task admitted");
    entered_rx.await.expect("task entered sync call");

    let deadline = Duration::from_millis(200);
    let start = tokio::time::Instant::now();
    let outstanding = owner.stop(&registry, None, deadline).await;
    assert_eq!(outstanding, 1);
    assert!(tokio::time::Instant::now() - start >= deadline);
    assert_eq!(owner.running(), 1);

    let _ = release_tx.send(());
    handle.await.expect("blocked task finishes after release");
    assert_eq!(owner.running(), 0);
}

// ── catch-up listens for shutdown during the stagger ────────────────────────

#[tokio::test(start_paused = true)]
async fn catchup_shutdown_during_stagger_skips_second_schedule_and_returns_promptly() {
    let clock = MockClock::new(0);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (_dir, storage) = temp_storage();
    let regs = vec![
        ScheduleRegistration {
            agent: "worker".to_string(),
            schedule: schedule_every("first", ScheduleMode::Spawn, None),
        },
        ScheduleRegistration {
            agent: "worker".to_string(),
            schedule: schedule_every("second", ScheduleMode::Spawn, None),
        },
    ];
    let service = WakeService::new(
        regs,
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()),
        tracer,
        noop_budget(),
        WakeServiceConfig {
            instance_id: "catchup-test".into(),
            tick_interval: Duration::from_millis(50),
            claim_ttl: Duration::from_secs(60),
            catchup_stagger: Duration::from_secs(5),
            max_consecutive_errors: 3,
        },
    );
    let mut first_rx = bus.write().await.subscribe("first", "foreign", None);
    let mut second_rx = bus.write().await.subscribe("second", "foreign", None);
    service.reconcile().expect("reconcile");
    clock.set(60_000);

    let handle = service.spawn();
    let first = tokio::time::timeout(Duration::from_secs(1), first_rx.recv())
        .await
        .expect("first schedule must fire")
        .expect("first event");
    assert_eq!(first.event_name, "first");

    let started = tokio::time::Instant::now();
    handle.shutdown();
    let result = tokio::time::timeout(Duration::from_secs(1), handle.join)
        .await
        .expect("catch-up must end promptly on shutdown")
        .expect("wake service join");
    assert!(result.is_ok(), "wake service failed: {result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown must end the stagger sleep"
    );
    assert!(
        second_rx.try_recv().is_err(),
        "the second past-due schedule must not fire after shutdown"
    );
    let state = storage
        .get_schedule_state("worker", "second")
        .unwrap()
        .unwrap();
    assert_eq!(state.last_status, ScheduleStatus::Pending);
    assert_eq!(state.consecutive_errors, 0);
}
