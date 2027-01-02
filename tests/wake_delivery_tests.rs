// Wake delivery during teardown and bounded admission (#768).
// Ordering uses held guards, gated handlers and paused time; no sleeps.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use async_trait::async_trait;
use forge::ast::{AgentDecl, Program, ScheduleMode, TopLevel};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::AgentProcess;
use forge::runtime::agent_lifecycle::{AgentLifecycle, AgentLifecycleError};
use forge::runtime::clock::{MockClock, SharedClock};
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::http_server::ForgeServer;
use forge::runtime::instance_registry::{
    InstanceRegistry, InstanceStatus, SharedInstanceRegistry, SharedProcessState,
};
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::task_owner::RunOwner;
use forge::runtime::wake_service::{
    BudgetQuery, FireOutcome, ScheduleRegistration, WakeService, WakeServiceConfig,
};
use forge::runtime::warded::AgentBlueprint;
use forge::runtime::webhook_driver::{WebhookDriver, WebhookRegistration};
use forge::runtime::webhook_rate_limiter::WebhookRateLimiter;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};
use uuid::Uuid;

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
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
        source: None,
    }
}

fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = ForgeStorage::open(&dir.path().join("wake-delivery.redb")).expect("open storage");
    (dir, Arc::new(storage))
}

fn seed_valid_note_memory(storage: &SharedStorage, agent: &str, text: &str) {
    let blob = serde_json::json!({
        "note": {
            "value": { "Text": text },
            "confidence": 1.0,
            "source": "Deterministic",
        }
    });
    storage
        .store(&format!("agent:{agent}:memory"), &blob.to_string())
        .expect("seed stored memory");
}

fn noop_budget() -> BudgetQuery {
    Arc::new(|_| None)
}

fn fast_config() -> WakeServiceConfig {
    WakeServiceConfig {
        instance_id: "test-instance".into(),
        tick_interval: StdDuration::from_millis(50),
        claim_ttl: StdDuration::from_secs(60),
        catchup_stagger: StdDuration::from_millis(1),
        max_consecutive_errors: 3,
    }
}

struct GatedMock {
    inner: MockProvider,
    gate: Arc<Notify>,
    entered: mpsc::UnboundedSender<String>,
    fail_after_gate: bool,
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
        if prompt.contains("gate") {
            self.gate.notified().await;
            if self.fail_after_gate {
                return Err(ProviderError::Unavailable {
                    provider: "mock".to_string(),
                    reason: "gated failure".to_string(),
                });
            }
        }
        self.inner.complete(req).await
    }
}

fn gated_providers_with_failure(
    fail_after_gate: bool,
) -> (
    Arc<ProviderRegistry>,
    mpsc::UnboundedReceiver<String>,
    Arc<Notify>,
) {
    let gate = Arc::new(Notify::new());
    let (entered_tx, entered_rx) = mpsc::unbounded_channel();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(GatedMock {
            inner: MockProvider::new("mock"),
            gate: gate.clone(),
            entered: entered_tx,
            fail_after_gate,
        }),
    );
    (Arc::new(registry), entered_rx, gate)
}

fn gated_providers() -> (
    Arc<ProviderRegistry>,
    mpsc::UnboundedReceiver<String>,
    Arc<Notify>,
) {
    gated_providers_with_failure(false)
}

struct PanicProvider;

#[async_trait]
impl LLMProvider for PanicProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        static CAPS: std::sync::OnceLock<ProviderCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(ProviderCapabilities::default)
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        panic!("panic provider call");
    }
}

fn panic_providers() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(PanicProvider));
    Arc::new(registry)
}

fn sp<T>(node: T) -> forge::ast::Spanned<T> {
    forge::ast::Spanned {
        node,
        span: forge::ast::Span { start: 0, end: 0 },
    }
}

fn schedule_every(name: &str, emit: &str) -> forge::ast::ScheduleField {
    forge::ast::ScheduleField {
        name: sp(name.to_string()),
        when: Some(sp(forge::ast::WhenExpr::Every(forge::ast::Duration {
            value: 30,
            unit: forge::ast::DurationUnit::Seconds,
        }))),
        mode: Some(sp(ScheduleMode::Wake)),
        prompt: None,
        emit: Some(sp(emit.to_string())),
        precision: None,
        duplicates: Vec::new(),
    }
}

async fn yield_until<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + StdDuration::from_secs(10);
    loop {
        if condition().await {
            return;
        }
        if Instant::now() >= deadline {
            panic!("condition not reached: {what}");
        }
        tokio::task::yield_now().await;
    }
}

fn say_texts(tracer: &Tracer) -> Vec<String> {
    tracer
        .captured_log()
        .into_iter()
        .filter_map(|(name, value)| {
            (name == "say").then(|| value["text"].as_str().unwrap_or_default().to_string())
        })
        .collect()
}

fn agent_started_count(tracer: &Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| name == "AgentStarted" && value["agent"] == agent)
        .count()
}

fn dropped_events(tracer: &Tracer) -> Vec<(String, String, String)> {
    tracer
        .captured_log()
        .into_iter()
        .filter_map(|(name, value)| {
            (name == "event_delivery_failed").then(|| {
                (
                    value["event_name"].as_str().unwrap_or_default().to_string(),
                    value["target_agent"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    value["reason"].as_str().unwrap_or_default().to_string(),
                )
            })
        })
        .collect()
}

async fn abort_detached(registry: &SharedInstanceRegistry) {
    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

fn payload(event_name: &str) -> EventPayload {
    EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    }
}

const TEARDOWN_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event Wake
  n: Number

event Inbound
  thread_ts: Text

agent worker
  memory persistent
    note: Text
  schedule check
    when: every 30s
    mode: wake
    emit: Wake
  correlate on Inbound.thread_ts
    mode: wake
  subscribe Stop
  on Stop(n: Number)
    memory.note = "new"
    result = reason "gate"
    retire
  on Wake(n: Number)
    say "handled:{memory.note}"
  on Inbound(thread_ts: Text)
    say "handled:{memory.note}"
"#;

#[allow(clippy::too_many_arguments)]
async fn begin_gated_teardown(
    program: &Program,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
    bus: &SharedEventBus,
    registry: &SharedInstanceRegistry,
    storage: Option<SharedStorage>,
    entered: &mut mpsc::UnboundedReceiver<String>,
) -> Uuid {
    let mut process = AgentProcess::new(
        agent_decl(program, "worker"),
        None,
        providers,
        Some(tracer.clone()),
        program.clone(),
        storage,
        Some(registry.clone()),
        None,
    )
    .with_identity_token();
    let old_id = process.identity().instance_id;
    let context = process.context().clone();
    let process_state = process.process_state();
    process = process.with_event_bus(bus.clone()).await;
    registry
        .write()
        .await
        .register_with_id_with_context_and_state(
            old_id,
            "worker",
            Some("worker"),
            context,
            process_state.clone(),
        );
    let cleanup_registry = registry.clone();
    tokio::spawn(async move {
        let result = process.run().await;
        cleanup_registry.write().await.unregister(&old_id);
        result
    });
    assert_eq!(bus.read().await.publish(&payload("Stop")), 1);
    let prompt = entered.recv().await.expect("provider channel closed");
    assert!(prompt.contains("gate"), "unexpected prompt: {prompt}");
    // The handler has written the new state and is gated before `retire`.
    // Mark the instance stopping through its shared state as shutdown admission
    // would, while keeping it in the registry until the handler retires.
    process_state.mark_stopping();
    old_id
}

fn teardown_lifecycle(
    program: &Program,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
    bus: &SharedEventBus,
    registry: &SharedInstanceRegistry,
    storage: &SharedStorage,
) -> Arc<AgentLifecycle> {
    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(program, "worker", providers, tracer),
    )]));
    Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ))
}

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn webhook_server(
    program: &Program,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
    bus: &SharedEventBus,
    registry: &SharedInstanceRegistry,
    storage: &SharedStorage,
) -> (
    Arc<AgentLifecycle>,
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<()>,
    tokio::sync::broadcast::Receiver<String>,
) {
    storage
        .upsert_wake_secret("worker", "trigger", "test-secret")
        .expect("wake secret");
    let blueprint = blueprint_from(program, "worker", providers.clone(), tracer);
    let lifecycle = Arc::new(AgentLifecycle::new(
        Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));
    let driver = WebhookDriver::new(vec![WebhookRegistration {
        agent: "worker".to_string(),
        trigger: "trigger".to_string(),
        mode: ScheduleMode::Wake,
        emit_event: "Wake".to_string(),
    }]);
    let empty = Program {
        boundary: None,
        items: Vec::new(),
    };
    let executor = TaskExecutor::new(empty, providers, Some(tracer.clone()));
    let (events_tx, events_rx) = tokio::sync::broadcast::channel::<String>(64);
    let server = ForgeServer::new(executor, None)
        .with_events_tx(events_tx)
        .with_event_bus(bus.clone())
        .with_webhook_driver(Arc::new(driver))
        .with_wake_storage(storage.clone())
        .with_agent_lifecycle(lifecycle.clone())
        .with_webhook_rate_limiter(Arc::new(WebhookRateLimiter::default_for_webhooks()));
    let (entered_tx, entered_rx) = mpsc::unbounded_channel::<()>();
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
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (lifecycle, addr, entered_rx, events_rx)
}

async fn post_webhook_response(addr: std::net::SocketAddr) -> (u16, String) {
    let body = b"{}";
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let url = format!("http://{addr}/wake/worker/trigger");
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(url)
        .header("content-type", "application/json")
        .header("x-hub-signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook request");
    let status = response.status().as_u16();
    let text = response.text().await.expect("webhook response body");
    (status, text)
}

async fn post_webhook(addr: std::net::SocketAddr) -> u16 {
    post_webhook_response(addr).await.0
}

async fn post_webhook_body(addr: std::net::SocketAddr, body: &[u8]) -> u16 {
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let url = format!("http://{addr}/wake/worker/trigger");
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(url)
        .header("content-type", "application/json")
        .header("x-hub-signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook request");
    response.status().as_u16()
}

// ── 1. Wake during teardown: scheduled, webhook and correlated ──────────────

#[tokio::test(flavor = "current_thread")]
async fn scheduled_wake_during_teardown_uses_new_instance_with_last_state() {
    let program = parse_program(TEARDOWN_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers();
    let lifecycle = teardown_lifecycle(
        &program,
        providers.clone(),
        &tracer,
        &bus,
        &registry,
        &storage,
    );

    let schedule = schedule_every("check", "Wake");
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule,
    }];
    let clock = MockClock::new(0);
    let service = Arc::new(
        WakeService::new(
            regs.clone(),
            bus.clone(),
            storage.clone(),
            Arc::new(clock.clone()) as SharedClock,
            tracer.clone(),
            noop_budget(),
            fast_config(),
        )
        .with_lifecycle(lifecycle.clone()),
    );
    service.reconcile().unwrap();
    clock.set(30_000);

    let old_id = begin_gated_teardown(
        &program,
        providers,
        &tracer,
        &bus,
        &registry,
        Some(storage.clone()),
        &mut entered,
    )
    .await;

    let fire = tokio::spawn({
        let service = service.clone();
        let regs = regs.clone();
        async move { service.fire_once(&regs[0]).await }
    });
    yield_until("schedule_fired traced", || async {
        tracer
            .captured_log()
            .iter()
            .any(|(name, _)| name == "schedule_fired")
    })
    .await;
    tokio::task::yield_now().await;
    assert!(
        !fire.is_finished(),
        "wake must wait for the ending instance"
    );

    gate.notify_one();
    let outcome = tokio::time::timeout(StdDuration::from_secs(5), fire)
        .await
        .expect("fire finished")
        .expect("fire join")
        .expect("fire result");
    assert!(matches!(outcome, FireOutcome::Delivered { subscribers: 1 }));

    yield_until("new instance handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:new")
    })
    .await;

    assert_eq!(say_texts(&tracer), vec!["handled:new".to_string()]);
    let live = registry.read().await.find_by_name("worker");
    assert_eq!(live.len(), 1);
    assert_ne!(live[0].instance_id, old_id);
    abort_detached(&registry).await;
}

#[tokio::test(flavor = "current_thread")]
async fn webhook_wake_during_teardown_uses_new_instance_with_last_state() {
    let program = parse_program(TEARDOWN_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers();
    let (_lifecycle, addr, mut webhook_entered, _events_rx) = webhook_server(
        &program,
        providers.clone(),
        &tracer,
        &bus,
        &registry,
        &storage,
    )
    .await;

    let old_id = begin_gated_teardown(
        &program,
        providers,
        &tracer,
        &bus,
        &registry,
        Some(storage.clone()),
        &mut entered,
    )
    .await;

    let request = tokio::spawn(async move { post_webhook(addr).await });
    webhook_entered
        .recv()
        .await
        .expect("webhook entry channel closed");
    tokio::task::yield_now().await;
    assert!(
        !request.is_finished(),
        "webhook must wait for the ending instance"
    );

    gate.notify_one();
    let status = request.await.expect("request join");
    assert_eq!(status, 202);

    yield_until("new instance handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:new")
    })
    .await;

    assert_eq!(say_texts(&tracer), vec!["handled:new".to_string()]);
    let live = registry.read().await.find_by_name("worker");
    assert_eq!(live.len(), 1);
    assert_ne!(live[0].instance_id, old_id);
    abort_detached(&registry).await;
}

const CORRELATION_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event Inbound
  thread_ts: Text

agent worker
  memory persistent
    note: Text
  correlate on Inbound.thread_ts
    mode: wake
  subscribe Stop
  on Stop(n: Number)
    memory.note = "new"
    result = reason "gate"
    retire
  on Inbound(thread_ts: Text)
    say "handled:{memory.note}"

fn main
  emit Inbound(thread_ts: "T1")
"#;

#[tokio::test(flavor = "current_thread")]
async fn correlated_emit_during_teardown_uses_new_instance_with_last_state() {
    let program = parse_program(CORRELATION_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    storage
        .upsert_correlation("worker", "thread_ts", "T1", "worker")
        .expect("seed correlation row");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers();
    let lifecycle = teardown_lifecycle(
        &program,
        providers.clone(),
        &tracer,
        &bus,
        &registry,
        &storage,
    );

    let driver = CorrelationDriver::new(
        storage.clone(),
        vec![CorrelationRegistration {
            agent_alias: "worker".into(),
            event_type: "Inbound".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: None,
        }],
    );
    let executor = TaskExecutor::new(program.clone(), providers.clone(), Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_storage(storage.clone())
        .with_correlation(driver, lifecycle.clone());

    let old_id = begin_gated_teardown(
        &program,
        providers,
        &tracer,
        &bus,
        &registry,
        Some(storage.clone()),
        &mut entered,
    )
    .await;

    let run = tokio::spawn(async move { executor.run().await });
    yield_until("correlation_hit traced", || async {
        tracer
            .captured_log()
            .iter()
            .any(|(name, _)| name == "correlation_hit")
    })
    .await;
    tokio::task::yield_now().await;
    assert!(!run.is_finished(), "emit must wait on the ending instance");

    gate.notify_one();
    let result = tokio::time::timeout(StdDuration::from_secs(5), run)
        .await
        .expect("run finished")
        .expect("run join");
    assert!(result.is_ok(), "correlated emit failed: {result:?}");

    yield_until("new instance handles inbound", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:new")
    })
    .await;

    assert_eq!(say_texts(&tracer), vec!["handled:new".to_string()]);
    let live = registry.read().await.find_by_name("worker");
    assert_eq!(live.len(), 1);
    assert_ne!(live[0].instance_id, old_id);
    abort_detached(&registry).await;
}

// ── Wake after shutdown under registry contention ───────────────────────────

const CONTENTION_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event Wake
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Stop
  subscribe Wake
  on Stop(n: Number)
    memory.note = "new"
    result = reason "gate"
    say result
  on Wake(n: Number)
    say "handled:{memory.note}"
"#;

#[tokio::test(flavor = "current_thread")]
async fn wake_after_stopping_shutdown_under_registry_contention_uses_new_instance() {
    let program = parse_program(CONTENTION_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers_with_failure(true);
    let lifecycle = teardown_lifecycle(&program, providers, &tracer, &bus, &registry, &storage);

    let old = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("old instance");
    assert!(!old.was_already_live);
    let foreign = registry.write().await.register("foreign", None);
    assert_eq!(bus.read().await.publish(&payload("Stop")), 1);
    let prompt = tokio::time::timeout(StdDuration::from_secs(5), entered.recv())
        .await
        .expect("provider entry timed out")
        .expect("provider channel closed");
    assert!(prompt.contains("gate"));

    let hold = registry.read().await;
    let writer = tokio::spawn({
        let registry = registry.clone();
        async move {
            let mut reg = registry.write().await;
            reg.unregister(&foreign);
        }
    });
    tokio::task::yield_now().await;

    let wake = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move {
            let (handle, guard) = lifecycle.rehydrate_or_spawn_for_publish("worker").await?;
            let delivered = guard.publish(&payload("Wake"));
            drop(guard);
            Ok::<_, AgentLifecycleError>((handle, delivered))
        }
    });
    tokio::task::yield_now().await;

    gate.notify_one();
    yield_until("old agent shutdown traced", || async {
        tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "AgentShutdown" && value["agent"] == "worker")
    })
    .await;

    drop(hold);
    let (handle, delivered) = tokio::time::timeout(StdDuration::from_secs(5), wake)
        .await
        .expect("wake finishes after the registry is released")
        .expect("wake join")
        .expect("wake succeeds");
    assert_ne!(
        handle.instance_id, old.instance_id,
        "wake must use a new instance after the old one stopped"
    );
    assert_eq!(delivered, 1);
    yield_until("new instance handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:new")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled:new".to_string()]);
    writer.await.expect("writer join");
    abort_detached(&registry).await;
}

// ── 2. Retirement between admission and publish ─────────────────────────────

const RETIRE_SRC: &str = r#"event Stop
  n: Number

event Wake
  n: Number

agent worker
  subscribe Stop
  subscribe Wake
  on Stop(n: Number)
    retire
  on Wake(n: Number)
    say "handled"
"#;

#[tokio::test(flavor = "current_thread")]
async fn agent_retiring_between_admission_and_publish_cannot_close_until_publish() {
    let program = parse_program(RETIRE_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(&program, "worker", providers, &tracer),
    )]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        None,
        None,
    ));

    let (handle, guard) = lifecycle
        .rehydrate_or_spawn_for_publish("worker")
        .await
        .expect("admission");

    assert_eq!(guard.publish(&payload("Stop")), 1);
    yield_until("agent marked stopping", || async {
        registry
            .read()
            .await
            .get(&handle.instance_id)
            .is_some_and(|info| info.status == InstanceStatus::Stopping)
    })
    .await;
    assert!(
        guard.instance_accepts_events(handle.instance_id),
        "inbox must still be open while the publish guard is held"
    );

    assert_eq!(guard.publish(&payload("Wake")), 1);
    assert!(
        guard.instance_accepts_events(handle.instance_id),
        "the retiring agent cannot close before the publish is done"
    );
    drop(guard);

    yield_until("dropped wake traced", || async {
        dropped_events(&tracer)
            .iter()
            .any(|(event, target, reason)| {
                event == "Wake" && target == "worker" && reason == "agent ended"
            })
    })
    .await;
    yield_until("old instance unregistered", || async {
        registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert!(
        say_texts(&tracer).is_empty(),
        "the event dropped from the retiring instance must not run its handler"
    );
    assert_eq!(
        registry.read().await.find_by_name("worker").len(),
        0,
        "no new instance is spawned once admission returned the old one"
    );
    abort_detached(&registry).await;
}

// ── 3. Bound reached: failure, 503, nothing published, later wake works ─────

const BOUND_SRC: &str = r#"use
  llm.reason

event Wake
  n: Number

event Inbound
  thread_ts: Text

agent worker
  memory persistent
    note: Text
  schedule check
    when: every 30s
    mode: wake
    emit: Wake
  correlate on Inbound.thread_ts
    mode: wake
  on Wake(n: Number)
    say "handled:{memory.note}"
  on Inbound(thread_ts: Text)
    say "handled:{memory.note}"

fn main
  emit Inbound(thread_ts: "T1")
"#;

fn stopped_dummy(registry: &SharedInstanceRegistry) -> Uuid {
    let process_state = SharedProcessState::running();
    process_state.mark_stopping();
    let mut guard = registry.try_write().expect("registry free");
    guard.register_with_id_with_state(Uuid::new_v4(), "worker", Some("worker"), process_state)
}

#[tokio::test(start_paused = true)]
async fn webhook_wake_reaching_bound_answers_503_publishes_nothing_and_later_wake_works() {
    let program = parse_program(BOUND_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "last");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config())
            .expect("mock providers"),
    );
    let (_lifecycle, addr, _webhook_entered, mut events_rx) =
        webhook_server(&program, providers, &tracer, &bus, &registry, &storage).await;
    let mut foreign_rx = bus.write().await.subscribe("Wake", "foreign", None);
    let dummy = stopped_dummy(&registry);

    let (first_status, first_body) = post_webhook_response(addr).await;
    assert_eq!(first_status, 503);
    assert!(
        first_body.contains("did not stop within the wake bound"),
        "webhook must report the wake error text, got {first_body:?}"
    );
    let failed = events_rx
        .try_recv()
        .expect("webhook_rehydrate_failed must be emitted");
    let failed: serde_json::Value = serde_json::from_str(&failed).expect("event json");
    assert_eq!(failed["event"], "webhook_rehydrate_failed");
    assert!(
        foreign_rx.try_recv().is_err(),
        "a bound-reached wake must publish nothing"
    );
    assert_eq!(
        registry.read().await.find_by_name("worker").len(),
        1,
        "only the blocking stopping instance remains"
    );

    registry.write().await.unregister(&dummy);
    let second = post_webhook(addr).await;
    assert_eq!(second, 202);

    yield_until("new instance handles later wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:last")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled:last".to_string()]);
    assert!(foreign_rx.try_recv().is_ok(), "the later wake is delivered");
    let live = registry.read().await.find_by_name("worker");
    assert_eq!(live.len(), 1);
    assert_ne!(live[0].instance_id, dummy);
    abort_detached(&registry).await;
}

#[tokio::test(start_paused = true)]
async fn scheduled_wake_reaching_bound_fails_publishes_nothing_and_later_wake_works() {
    let program = parse_program(BOUND_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "last");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config())
            .expect("mock providers"),
    );
    let lifecycle = Arc::new(AgentLifecycle::new(
        Arc::new(HashMap::from([(
            "worker".to_string(),
            blueprint_from(&program, "worker", providers, &tracer),
        )])),
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule: schedule_every("check", "Wake"),
    }];
    let clock = MockClock::new(0);
    let service = WakeService::new(
        regs.clone(),
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()) as SharedClock,
        tracer.clone(),
        noop_budget(),
        fast_config(),
    )
    .with_lifecycle(lifecycle.clone());
    service.reconcile().unwrap();
    clock.set(30_000);
    let mut foreign_rx = bus.write().await.subscribe("Wake", "foreign", None);
    let dummy = stopped_dummy(&registry);

    let outcome = service
        .fire_once(&regs[0])
        .await
        .expect("bound fire result");
    assert_eq!(outcome, FireOutcome::NoSubscribers);
    assert!(foreign_rx.try_recv().is_err(), "nothing may be published");
    let state = storage
        .get_schedule_state("worker", "check")
        .unwrap()
        .expect("schedule state");
    assert_eq!(
        state.last_status,
        forge::runtime::storage::ScheduleStatus::Error
    );
    let errored = tracer
        .captured_log()
        .into_iter()
        .find(|(name, _)| name == "schedule_errored")
        .expect("schedule_errored traced");
    assert!(errored.1["error"]
        .as_str()
        .unwrap_or_default()
        .contains("did not stop within the wake bound"));

    registry.write().await.unregister(&dummy);
    clock.set(state.next_run_at_ms);
    let outcome = service
        .fire_once(&regs[0])
        .await
        .expect("later fire result");
    assert!(matches!(outcome, FireOutcome::Delivered { .. }));
    yield_until("new instance handles later wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:last")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled:last".to_string()]);
    abort_detached(&registry).await;
}

#[tokio::test(start_paused = true)]
async fn correlated_emit_reaching_bound_returns_error_publishes_nothing_and_later_wake_works() {
    let program = parse_program(CORRELATION_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    storage
        .upsert_correlation("worker", "thread_ts", "T1", "worker")
        .expect("seed correlation row");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config())
            .expect("mock providers"),
    );
    let lifecycle = Arc::new(AgentLifecycle::new(
        Arc::new(HashMap::from([(
            "worker".to_string(),
            blueprint_from(&program, "worker", providers.clone(), &tracer),
        )])),
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));
    let driver = CorrelationDriver::new(
        storage.clone(),
        vec![CorrelationRegistration {
            agent_alias: "worker".into(),
            event_type: "Inbound".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: None,
        }],
    );
    let executor = TaskExecutor::new(program.clone(), providers, Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_storage(storage.clone())
        .with_correlation(driver, lifecycle);
    let mut foreign_rx = bus.write().await.subscribe("Inbound", "foreign", None);
    let dummy = stopped_dummy(&registry);

    let err = executor
        .run()
        .await
        .expect_err("bound-reached correlated emit must error");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message.contains("did not stop within the wake bound")),
        "unexpected error: {err:?}"
    );
    assert!(foreign_rx.try_recv().is_err(), "nothing may be published");

    registry.write().await.unregister(&dummy);
    seed_valid_note_memory(&storage, "worker", "last");
    let result = executor.run().await;
    assert!(result.is_ok(), "later correlated emit failed: {result:?}");
    yield_until("new instance handles later inbound", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:last")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled:last".to_string()]);
    assert!(foreign_rx.try_recv().is_ok(), "the later emit is delivered");
    abort_detached(&registry).await;
}

// ── A wake starts at most one instance when the new one retires in on start ─

const RETIRE_ON_START_SRC: &str = r#"event Wake
  n: Number

agent worker
  subscribe Wake
  on start
    say "start"
    retire
  on Wake(n: Number)
    say "handled"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_wake_retire_on_start_starts_once_and_traces_dropped_event() {
    let program = parse_program(RETIRE_ON_START_SRC);
    let (_dir, storage) = temp_storage();
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let lifecycle = teardown_lifecycle(&program, providers, &tracer, &bus, &registry, &storage);
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule: schedule_every("check", "Wake"),
    }];
    let clock = MockClock::new(0);
    let service = WakeService::new(
        regs.clone(),
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()) as SharedClock,
        tracer.clone(),
        noop_budget(),
        fast_config(),
    )
    .with_lifecycle(lifecycle);
    service.reconcile().unwrap();
    clock.set(30_000);

    let outcome = service.fire_once(&regs[0]).await.expect("scheduled wake");
    assert!(matches!(outcome, FireOutcome::Delivered { subscribers: 1 }));
    yield_until("retire-on-start agent shutdown traced", || async {
        dropped_events(&tracer)
            .iter()
            .any(|(event, target, reason)| {
                event == "Wake" && target == "worker" && reason == "agent ended"
            })
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["start".to_string()]);
    assert_eq!(
        agent_started_count(&tracer, "worker"),
        1,
        "one wake must start at most one instance"
    );
    abort_detached(&registry).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_wake_retire_on_start_starts_once_and_traces_dropped_event() {
    let program = parse_program(RETIRE_ON_START_SRC);
    let (_dir, storage) = temp_storage();
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let (_lifecycle, addr, _webhook_entered, _events_rx) =
        webhook_server(&program, providers, &tracer, &bus, &registry, &storage).await;

    let status = post_webhook(addr).await;
    assert_eq!(status, 202);
    yield_until("retire-on-start agent shutdown traced", || async {
        dropped_events(&tracer)
            .iter()
            .any(|(event, target, reason)| {
                event == "Wake" && target == "worker" && reason == "agent ended"
            })
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["start".to_string()]);
    assert_eq!(
        agent_started_count(&tracer, "worker"),
        1,
        "one wake must start at most one instance"
    );
    abort_detached(&registry).await;
}

// ── 4. Two wakes at once during teardown ────────────────────────────────────

const TWO_WAKE_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event WakeA
  n: Number

event WakeB
  n: Number

agent worker
  subscribe Stop
  subscribe WakeA
  subscribe WakeB
  on Stop(n: Number)
    result = reason "gate"
    retire
  on WakeA(n: Number)
    say "handled-a"
  on WakeB(n: Number)
    say "handled-b"
"#;

#[tokio::test(flavor = "current_thread")]
async fn two_wakes_during_teardown_keep_one_new_instance_and_handle_each_event_once() {
    let program = parse_program(TWO_WAKE_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers();
    let lifecycle = Arc::new(AgentLifecycle::new(
        Arc::new(HashMap::from([(
            "worker".to_string(),
            blueprint_from(&program, "worker", providers.clone(), &tracer),
        )])),
        registry.clone(),
        bus.clone(),
        None,
        None,
    ));

    let old_id = begin_gated_teardown(
        &program,
        providers,
        &tracer,
        &bus,
        &registry,
        None,
        &mut entered,
    )
    .await;

    let wake_a = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move {
            let (_handle, guard) = lifecycle.rehydrate_or_spawn_for_publish("worker").await?;
            guard.publish(&payload("WakeA"));
            Ok::<(), AgentLifecycleError>(())
        }
    });
    tokio::task::yield_now().await;
    let wake_b = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move {
            let (_handle, guard) = lifecycle.rehydrate_or_spawn_for_publish("worker").await?;
            guard.publish(&payload("WakeB"));
            Ok::<(), AgentLifecycleError>(())
        }
    });
    tokio::task::yield_now().await;
    assert!(!wake_a.is_finished());
    assert!(!wake_b.is_finished());

    gate.notify_one();
    let (a, b) = tokio::time::timeout(StdDuration::from_secs(5), async {
        let (a, b) = tokio::join!(wake_a, wake_b);
        (a.expect("wake a join"), b.expect("wake b join"))
    })
    .await
    .expect("both wakes finish");
    assert!(a.is_ok(), "wake a failed: {a:?}");
    assert!(b.is_ok(), "wake b failed: {b:?}");

    yield_until("both events handled", || async {
        let says = say_texts(&tracer);
        says.iter().any(|t| t == "handled-a") && says.iter().any(|t| t == "handled-b")
    })
    .await;
    let mut says = say_texts(&tracer);
    says.sort();
    assert_eq!(says, vec!["handled-a".to_string(), "handled-b".to_string()]);
    let live = registry.read().await.find_by_name("worker");
    assert_eq!(live.len(), 1, "exactly one replacement instance");
    assert_ne!(live[0].instance_id, old_id);
    abort_detached(&registry).await;
}

// ── 5. Dropped queued events are traced ──────────────────────────────────────

const QUEUE_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event Wake
  n: Number

agent worker
  subscribe Stop
  subscribe Wake
  on Stop(n: Number)
    result = reason "gate"
    retire
  on Wake(n: Number)
    say "handled"
"#;

#[tokio::test(flavor = "current_thread")]
async fn queued_events_dropped_on_retire_are_traced_as_agent_ended() {
    let program = parse_program(QUEUE_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, gate) = gated_providers();
    let lifecycle = Arc::new(AgentLifecycle::new(
        Arc::new(HashMap::from([(
            "worker".to_string(),
            blueprint_from(&program, "worker", providers, &tracer),
        )])),
        registry.clone(),
        bus.clone(),
        None,
        None,
    ));

    let old = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("old instance");
    assert_eq!(bus.read().await.publish(&payload("Stop")), 1);
    let prompt = tokio::time::timeout(StdDuration::from_secs(5), entered.recv())
        .await
        .expect("provider entry timed out")
        .expect("provider channel closed");
    assert!(prompt.contains("gate"));

    assert_eq!(bus.read().await.publish(&payload("Wake")), 1);
    assert_eq!(bus.read().await.publish(&payload("Wake")), 1);
    gate.notify_one();

    yield_until("both queued wakes traced as agent ended", || async {
        dropped_events(&tracer)
            .iter()
            .filter(|(event, target, reason)| {
                event == "Wake" && target == "worker" && reason == "agent ended"
            })
            .count()
            == 2
    })
    .await;
    yield_until("old instance unregistered", || async {
        registry.read().await.get(&old.instance_id).is_none()
    })
    .await;
    assert!(say_texts(&tracer).is_empty());
    abort_detached(&registry).await;
}

// ── 6. A panicked agent task does not stall the next wake ────────────────────

const PANIC_SRC: &str = r#"use
  llm.reason

event Panic
  n: Number

event Wake
  n: Number

agent worker
  subscribe Panic
  subscribe Wake
  on Panic(n: Number)
    result = reason "panic provider"
    say result
  on Wake(n: Number)
    say "handled-wake"
"#;

#[tokio::test(start_paused = true)]
async fn wake_after_panicked_agent_task_replaces_stale_instance_without_waiting_for_bound() {
    let program = parse_program(PANIC_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = panic_providers();
    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(&program, "worker", providers.clone(), &tracer),
    )]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        None,
        None,
    ));

    let mut process = AgentProcess::new(
        agent_decl(&program, "worker"),
        None,
        providers,
        Some(tracer.clone()),
        program.clone(),
        None,
        Some(registry.clone()),
        None,
    )
    .with_identity_token();
    let old_id = process.identity().instance_id;
    let context = process.context().clone();
    let process_state = process.process_state();
    process = process.with_event_bus(bus.clone()).await;
    registry
        .write()
        .await
        .register_with_id_with_context_and_state(
            old_id,
            "worker",
            Some("worker"),
            context,
            process_state,
        );

    let task = tokio::spawn(async move { process.run().await });
    assert_eq!(bus.read().await.publish(&payload("Panic")), 1);
    let join = task.await.expect_err("agent task must panic");
    assert!(join.is_panic());
    assert!(
        registry
            .read()
            .await
            .get(&old_id)
            .is_some_and(|info| info.status == InstanceStatus::Ended),
        "the stale registry entry remains after the task drops without shutdown"
    );

    let (handle, guard) = tokio::time::timeout(
        StdDuration::from_secs(1),
        lifecycle.rehydrate_or_spawn_for_publish("worker"),
    )
    .await
    .expect("wake must not wait for the 5 s bound on a closed sender")
    .expect("wake after panic succeeds");
    assert!(!handle.was_already_live);
    assert_ne!(handle.instance_id, old_id);
    assert!(registry.read().await.get(&old_id).is_none());
    assert_eq!(guard.publish(&payload("Wake")), 1);

    yield_until("new instance handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled-wake")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled-wake".to_string()]);
    abort_detached(&registry).await;
}

// ── 7. Ended children are replaced by the next wake ─────────────────────────

const SPAWN_RETIRE_SRC: &str = r#"event Kick
  n: Number

event Stop
  n: Number

event Wake
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Stop
  subscribe Wake
  on Stop(n: Number)
    memory.note = "child"
    retire
  on Wake(n: Number)
    say "handled:{memory.note}"
  if stuck for 3 turns
    say "stuck"

agent parent
  subscribe Kick
  on Kick(n: Number)
    spawn worker as "child"
    say "spawned"
"#;

#[tokio::test(flavor = "current_thread")]
async fn spawned_child_that_retires_is_replaced_by_scheduled_wake_with_stored_memory() {
    let program = parse_program(SPAWN_RETIRE_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));

    let mut parent = AgentProcess::new(
        agent_decl(&program, "parent"),
        None,
        providers.clone(),
        Some(tracer.clone()),
        program.clone(),
        Some(storage.clone()),
        Some(registry.clone()),
        None,
    )
    .with_stdout_echo(false);
    let owner = RunOwner::new();
    parent = parent
        .with_run_owner(owner.clone())
        .with_event_bus(bus.clone())
        .await;
    let parent_task = tokio::spawn(async move { parent.run().await });

    assert_eq!(bus.read().await.publish(&payload("Kick")), 1);
    yield_until("spawned child registered and running", || async {
        !registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert_eq!(bus.read().await.publish(&payload("Stop")), 1);
    yield_until("child retired and task finished", || async {
        tracer.captured_log().iter().any(|(name, value)| {
            name == "AgentShutdown" && value["agent"] == "worker" && value["reason"] == "retire"
        }) && registry.write().await.detached_running(Some(&owner)) == 0
    })
    .await;
    assert!(!registry.read().await.find_by_name("worker").is_empty());

    let lifecycle = teardown_lifecycle(&program, providers, &tracer, &bus, &registry, &storage);
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule: schedule_every("check", "Wake"),
    }];
    let clock = MockClock::new(0);
    let service = WakeService::new(
        regs.clone(),
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()) as SharedClock,
        tracer.clone(),
        noop_budget(),
        fast_config(),
    )
    .with_lifecycle(lifecycle);
    service.reconcile().unwrap();
    clock.set(30_000);

    let outcome = service.fire_once(&regs[0]).await.expect("scheduled wake");
    assert!(
        matches!(outcome, FireOutcome::Delivered { subscribers: 1 }),
        "unexpected wake outcome: {outcome:?}"
    );
    yield_until("replacement handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:child")
    })
    .await;
    assert_eq!(
        say_texts(&tracer)
            .iter()
            .filter(|t| t.as_str() == "handled:child")
            .count(),
        1
    );
    assert_eq!(registry.read().await.find_by_name("worker").len(), 1);

    abort_detached(&registry).await;
    parent_task.abort();
    let _ = parent_task.await;
}

const SPAWN_PANIC_SRC: &str = r#"use
  llm.reason

event Kick
  n: Number

event Boom
  n: Number

event Wake
  n: Number

event Never
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Boom
  subscribe Wake
  on Boom(n: Number)
    result = reason "boom"
    say result
  on Wake(n: Number)
    say "handled:{memory.note}"
  if stuck for 3 turns
    say "stuck"

agent other
  subscribe Never
  on Never(n: Number)
    say "never"

agent parent
  subscribe Kick
  on Kick(n: Number)
    spawn worker as "child"
    say "spawned"
"#;

#[tokio::test(flavor = "current_thread")]
async fn spawned_child_that_panics_is_replaced_after_prune_closed() {
    let program = parse_program(SPAWN_PANIC_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = panic_providers();

    let mut parent = AgentProcess::new(
        agent_decl(&program, "parent"),
        None,
        providers.clone(),
        Some(tracer.clone()),
        program.clone(),
        Some(storage.clone()),
        Some(registry.clone()),
        None,
    )
    .with_stdout_echo(false);
    let owner = RunOwner::new();
    parent = parent
        .with_run_owner(owner.clone())
        .with_event_bus(bus.clone())
        .await;
    let parent_task = tokio::spawn(async move { parent.run().await });

    assert_eq!(bus.read().await.publish(&payload("Kick")), 1);
    yield_until("spawned child registered", || async {
        !registry.read().await.find_by_name("worker").is_empty()
    })
    .await;
    assert_eq!(bus.read().await.publish(&payload("Boom")), 1);
    yield_until("child panicked and task finished", || async {
        tracer.captured_log().iter().any(|(name, value)| {
            name == "AgentShutdown" && value["agent"] == "worker" && value["reason"] == "panic"
        }) && registry.write().await.detached_running(Some(&owner)) == 0
    })
    .await;

    let mut other = AgentProcess::new(
        agent_decl(&program, "other"),
        None,
        providers.clone(),
        Some(tracer.clone()),
        program.clone(),
        Some(storage.clone()),
        Some(registry.clone()),
        None,
    )
    .with_stdout_echo(false);
    other = other.with_event_bus(bus.clone()).await;
    let other_task = tokio::spawn(async move { other.run().await });
    assert_eq!(
        bus.read().await.subscriber_count("Boom"),
        0,
        "starting another agent prunes the panicked child's closed subscriptions"
    );

    let lifecycle = teardown_lifecycle(&program, providers, &tracer, &bus, &registry, &storage);
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule: schedule_every("check", "Wake"),
    }];
    let clock = MockClock::new(0);
    let service = WakeService::new(
        regs.clone(),
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()) as SharedClock,
        tracer.clone(),
        noop_budget(),
        fast_config(),
    )
    .with_lifecycle(lifecycle);
    service.reconcile().unwrap();
    clock.set(30_000);

    let outcome = service.fire_once(&regs[0]).await.expect("scheduled wake");
    assert!(
        matches!(outcome, FireOutcome::Delivered { subscribers: 1 }),
        "unexpected wake outcome: {outcome:?}"
    );
    yield_until("replacement handles wake", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:old")
    })
    .await;
    assert_eq!(
        say_texts(&tracer)
            .iter()
            .filter(|t| t.as_str() == "handled:old")
            .count(),
        1
    );
    assert_eq!(registry.read().await.find_by_name("worker").len(), 1);

    abort_detached(&registry).await;
    other_task.abort();
    let _ = other_task.await;
    parent_task.abort();
    let _ = parent_task.await;
}

// ── 8. Webhook wake implies the `emit` subscription ─────────────────────────

async fn webhook_wake_handles_once(source: &str) {
    let program = parse_program(source);
    let (_dir, storage) = temp_storage();
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let (_lifecycle, addr, _webhook_entered, _events_rx) =
        webhook_server(&program, providers, &tracer, &bus, &registry, &storage).await;

    let status = post_webhook(addr).await;
    assert_eq!(status, 202, "webhook wake must be accepted");
    yield_until("webhook handler ran once", || async {
        say_texts(&tracer).iter().any(|t| t == "handled-once")
    })
    .await;
    tokio::task::yield_now().await;
    assert_eq!(say_texts(&tracer), vec!["handled-once".to_string()]);
    abort_detached(&registry).await;
}

#[tokio::test(flavor = "current_thread")]
async fn webhook_wake_without_subscribe_reaches_the_handler_once() {
    webhook_wake_handles_once(
        r#"event Wake
  n: Number

agent worker
  webhook trigger
    mode: wake
    emit: Wake
  on Wake(n: Number)
    say "handled-once"
"#,
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn webhook_wake_with_explicit_subscribe_reaches_the_handler_once() {
    webhook_wake_handles_once(
        r#"event Wake
  n: Number

agent worker
  webhook trigger
    mode: wake
    emit: Wake
  subscribe Wake
  on Wake(n: Number)
    say "handled-once"
"#,
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn webhook_wake_keeps_existing_subscribe_filter() {
    let program = parse_program(
        r#"event Wake
  n: Number

agent worker
  webhook trigger
    mode: wake
    emit: Wake
  subscribe Wake where n > 5
  on Wake(n: Number)
    say "handled:{n}"
"#,
    );
    let (_dir, storage) = temp_storage();
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let (_lifecycle, addr, _webhook_entered, _events_rx) =
        webhook_server(&program, providers, &tracer, &bus, &registry, &storage).await;

    assert_eq!(post_webhook_body(addr, br#"{"n":1}"#).await, 202);
    assert_eq!(post_webhook_body(addr, br#"{"n":9}"#).await, 202);
    yield_until("handler ran for n=9", || async {
        say_texts(&tracer).iter().any(|t| t == "handled:9")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["handled:9".to_string()]);
    abort_detached(&registry).await;
}

#[tokio::test(flavor = "current_thread")]
async fn webhook_wake_reaching_no_receiver_answers_503_without_webhook_received() {
    let program = parse_program(
        r#"event Wake
  n: Number

agent worker
  on start
    say "started"
"#,
    );
    let (_dir, storage) = temp_storage();
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let (_lifecycle, addr, _webhook_entered, mut events_rx) =
        webhook_server(&program, providers, &tracer, &bus, &registry, &storage).await;

    let (status, body) = post_webhook_response(addr).await;
    assert_eq!(status, 503);
    assert!(
        body.contains("reached no subscriber"),
        "unexpected failure body: {body}"
    );
    let failed = events_rx
        .try_recv()
        .expect("webhook_rehydrate_failed must be emitted");
    let failed: serde_json::Value = serde_json::from_str(&failed).expect("event json");
    assert_eq!(failed["event"], "webhook_rehydrate_failed");
    assert!(
        events_rx.try_recv().is_err(),
        "a failed wake must trace no webhook_received"
    );
    abort_detached(&registry).await;
}

// ── 9. An aborted agent traces its queued events ────────────────────────────

const ABORT_QUEUE_SRC: &str = r#"use
  llm.reason

event Stop
  n: Number

event Wake
  n: Number

agent worker
  subscribe Stop
  subscribe Wake
  on Stop(n: Number)
    result = reason "gate"
    say result
  on Wake(n: Number)
    say "handled"
"#;

#[tokio::test(flavor = "current_thread")]
async fn aborted_agent_with_two_queued_events_traces_two_failed_deliveries() {
    let program = parse_program(ABORT_QUEUE_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (providers, mut entered, _gate) = gated_providers();
    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(&program, "worker", providers, &tracer),
    )]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        None,
        None,
    ));

    let _old = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("old instance");
    assert_eq!(bus.read().await.publish(&payload("Stop")), 1);
    let prompt = entered.recv().await.expect("provider channel closed");
    assert!(prompt.contains("gate"));
    assert_eq!(bus.read().await.publish(&payload("Wake")), 1);
    assert_eq!(bus.read().await.publish(&payload("Wake")), 1);

    abort_detached(&registry).await;
    yield_until("two queued wakes traced as agent ended", || async {
        dropped_events(&tracer)
            .iter()
            .filter(|(event, target, reason)| {
                event == "Wake" && target == "worker" && reason == "agent ended"
            })
            .count()
            == 2
    })
    .await;
    assert_eq!(dropped_events(&tracer).len(), 2);
    assert!(say_texts(&tracer).is_empty());
}

// ── 10. Correlated `emit:` publication and zero-delivery error ──────────────

const CORRELATION_EMIT_SRC: &str = r#"#! boundary: server

event Inbound
  thread_ts: Text
  text: Text

event Reply
  thread_ts: Text
  text: Text

agent worker
  memory persistent
    thread_ts: Text
  correlate on Inbound.thread_ts
    mode: wake
    emit: Reply
  on Reply(thread_ts: Text, text: Text)
    say "reply:{thread_ts}:{text}"

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1", text: "hello")
  give "ok"
"#;

#[tokio::test(flavor = "current_thread")]
async fn correlated_wake_publishes_emit_event_and_inbound_event_once() {
    let program = parse_program(CORRELATION_EMIT_SRC);
    let (_dir, storage) = temp_storage();
    storage
        .upsert_correlation("worker", "thread_ts", "T1", "worker")
        .expect("seed correlation row");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let lifecycle = teardown_lifecycle(
        &program,
        providers.clone(),
        &tracer,
        &bus,
        &registry,
        &storage,
    );
    let driver = CorrelationDriver::new(
        storage.clone(),
        vec![CorrelationRegistration {
            agent_alias: "worker".into(),
            event_type: "Inbound".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: Some("Reply".into()),
        }],
    );
    let executor = TaskExecutor::new(program.clone(), providers, Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_storage(storage.clone())
        .with_correlation(driver, lifecycle);
    let mut inbound_rx = bus
        .write()
        .await
        .subscribe("Inbound", "other_listener", None);

    executor
        .exec_endpoint("trigger", HashMap::new(), None)
        .await
        .expect("endpoint emit must succeed");

    yield_until("reply handler ran once", || async {
        say_texts(&tracer).iter().any(|t| t == "reply:T1:hello")
    })
    .await;
    assert_eq!(say_texts(&tracer), vec!["reply:T1:hello".to_string()]);
    let inbound = inbound_rx
        .try_recv()
        .expect("other subscriber gets the inbound event");
    assert_eq!(inbound.event_name, "Inbound");
    assert_eq!(format!("{}", inbound.fields["thread_ts"].value), "T1");
    assert_eq!(format!("{}", inbound.fields["text"].value), "hello");
    assert!(
        inbound_rx.try_recv().is_err(),
        "the inbound event is published once"
    );
    abort_detached(&registry).await;
}

const CORRELATION_NO_TARGET_SRC: &str = r#"#! boundary: server

event Inbound
  thread_ts: Text

event Reply
  thread_ts: Text

agent worker
  on start
    say "ready"

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1")
  give "ok"
"#;

#[tokio::test(flavor = "current_thread")]
async fn correlated_wake_with_no_delivery_returns_error() {
    // The program passes `forge check`; the correlation driver targets a
    // hand-wired agent declaration that has no subscription for the wake's
    // target event, so the wake must fail instead of reporting success.
    let program = parse_program(CORRELATION_NO_TARGET_SRC);
    let (_dir, storage) = temp_storage();
    storage
        .upsert_correlation("worker", "thread_ts", "T1", "worker")
        .expect("seed correlation row");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let providers = Arc::new(ProviderRegistry::new("test"));
    let lifecycle = teardown_lifecycle(
        &program,
        providers.clone(),
        &tracer,
        &bus,
        &registry,
        &storage,
    );
    let driver = CorrelationDriver::new(
        storage.clone(),
        vec![CorrelationRegistration {
            agent_alias: "worker".into(),
            event_type: "Inbound".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: Some("Reply".into()),
        }],
    );
    let executor = TaskExecutor::new(program.clone(), providers, Some(tracer))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_storage(storage.clone())
        .with_correlation(driver, lifecycle);

    let err = executor
        .exec_endpoint("trigger", HashMap::new(), None)
        .await
        .expect_err("a correlated wake that reaches no subscriber must fail");
    assert!(
        matches!(
            err,
            RuntimeError::FlowError(ref message)
                if message.contains("event 'Reply' reached no subscriber")
        ),
        "unexpected error: {err:?}"
    );
    abort_detached(&registry).await;
}
