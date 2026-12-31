// Issue #741: work a returned request or run aborted publishes nothing more.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{ScheduleMode, TopLevel};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentContext, AgentProcess};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::http_server::ForgeServer;
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::session_manager::{
    default_session_dir, NoopSessionController, SessionConfig, SessionDriver, SessionDriverEvent,
    SessionManager, SessionRuntimeHandle, SessionState,
};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::AgentBlueprint;
use forge::tracer::Tracer;
use tokio::sync::mpsc;

const ENDPOINT_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    emit Item(n: 1)
    give result

endpoint probe() -> Text
  result = try twostage() or "fallback"
  give result
"#;

const NESTED_ENDPOINT_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow inner
  gives Text

  stage held
    result = reason "held probe"
    emit Item(n: 1)
    give result

flow outer
  gives Text

  stage fail
    give reason "fail probe"

  stage call_inner
    give inner()

endpoint probe() -> Text
  result = try outer() or "fallback"
  give result
"#;

const INLINE_SPAWN_ENDPOINT_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow spawnflow
  gives Text

  stage fail
    give reason "fail probe"

  stage held
    result = reason "held probe"
    spawn inline_child as "i"
    give result

agent inline_child
  on start
    emit Item(n: 2)
    retire

endpoint probe() -> Text
  result = try spawnflow() or "fallback"
  give result
"#;

const NORMAL_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow normalflow
  gives Text

  stage one
    result = reason "first probe"
    emit Item(n: 1)
    give result

  stage two
    result = reason "second probe"
    emit Item(n: 2)
    give result

endpoint run() -> Text
  result = normalflow()
  give "ok"
"#;

const FN_MAIN_FLOW: &str = r#"use
  llm.reason

event Item
  n: Number

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    emit Item(n: 1)
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#;

const OBSERVER_SYSTEM: &str = r#"event Item
  n: Number

agent observer
  subscribe Item
  on Item(n: Number)
    say "got {n}"
    if n == 2
      retire

system shared
  use
    o: observer
"#;

const DETACHED_SYSTEM_FLOW: &str = r#"use
  llm.reason

event Item
  n: Number

flow two
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    spawn worker as "w"
    result = reason "held probe"
    emit Item(n: 1)
    give result

agent worker
  on start
    result = reason "child probe"
    emit Item(n: 2)
    retire

agent host
  on start
    result = try two() or "fallback"
    say result
    retire

system detach
  use
    h: host
"#;

const LATE_SAY_FLOW: &str = r#"#! boundary: server

use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    say "late say"
    give result

endpoint probe() -> Text
  result = try twostage() or "fallback"
  give result
"#;

const LATE_ESCALATE_FLOW: &str = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    escalate to human
    give result

agent host
  on start
    result = try twostage() or "fallback"
    say result
"#;

const TRY_LATE_SAY_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow inner
  gives Text

  stage one
    emit Item(n: 1)
    give "inner"

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    x = try inner() or "late"
    say x
    give result

endpoint probe() -> Text
  result = try twostage() or "fallback"
  give result
"#;

const CORRELATED_LATE_ARGUMENT_EMIT: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Text

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    emit Item(n: reason "held probe")
    give "late"

agent target
  subscribe Item
  on start
    say "target started"
    retire

endpoint probe() -> Text
  result = try twostage() or "fallback"
  give result
"#;

const LATE_SPAWN_FLOW: &str = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    spawn worker as "{reason "held probe"}"
    give "late"

agent worker
  on start
    say "child started"
    retire

agent host
  on start
    result = try twostage() or "fallback"
    say result
"#;

const LATE_SESSION_FLOW: &str = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = session "held-session" agent "fake" prompt "{reason "held probe"}"
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#;

const LATE_POOL_FLOW: &str = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = workers.send("run", reason "held probe")
    give result

task Worker
  needs input: Text
  gives Text
  do
    say "worker-ran"
    give "worker answer"

pool workers
  workers: Worker * 1
  strategy: fastest

fn main
  result = try twostage() or "fallback"
  say result
"#;

const LATE_TRY_FALLBACK_FLOW: &str = r#"use
  llm.reason

event Item
  n: Number

flow inner
  gives Text

  stage one
    emit Item(n: reason "held probe")
    give "inner"

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = try inner() or reason "fallback probe"
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#;

const LATE_EMIT_REMAINING_ARG_FLOW: &str = r#"use
  llm.reason

event Item
  first: Text
  second: Text

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    emit Item(first: reason "held probe", second: reason "later probe")
    give "late"

fn main
  result = try twostage() or "fallback"
  say result
"#;

fn response(name: &str, content: &str) -> CompletionResponse {
    CompletionResponse {
        content: content.to_string(),
        tool_calls: vec![],
        tokens_in: 1,
        tokens_out: 1,
        latency_ms: 1,
        model_used: "mock-model".to_string(),
        provider_name: name.to_string(),
        cost_usd: 0.0,
        confidence: forge::llm::AnswerConfidence::measured(0.85),
    }
}

fn mock_providers() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

enum StageRelease {
    Sync(std::sync::mpsc::Receiver<()>),
    Async(Arc<tokio::sync::Notify>),
}

struct LateEmitProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<HashMap<String, StageRelease>>,
}

#[async_trait]
impl LLMProvider for LateEmitProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("fail") {
            "fail"
        } else if req.prompt.contains("helderr") {
            "helderr"
        } else if req.prompt.contains("held") {
            "held"
        } else {
            "child"
        };
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        match release {
            StageRelease::Sync(rx) => rx.recv().expect("the test releases the stage"),
            StageRelease::Async(notify) => notify.notified().await,
        }
        match label {
            "fail" | "helderr" => Err(ProviderError::Rejected {
                provider: self.name.clone(),
                reason: format!("{label} stage failed"),
            }),
            _ => Ok(response(&self.name, "stage answer")),
        }
    }
}

struct ProviderGates {
    sync_senders: HashMap<String, std::sync::mpsc::Sender<()>>,
    async_releases: HashMap<String, Arc<tokio::sync::Notify>>,
}

impl ProviderGates {
    fn release(&self, label: &str) {
        if let Some(tx) = self.sync_senders.get(label) {
            tx.send(()).expect("release sync stage");
        } else {
            self.async_releases
                .get(label)
                .expect("known stage label")
                .notify_one();
        }
    }

    fn guard(&self) -> ReleaseGuard {
        ReleaseGuard {
            sync_senders: self.sync_senders.clone(),
            async_releases: self.async_releases.clone(),
        }
    }
}

/// Unblocks every gated provider call if a test fails before releasing it,
/// so a synchronous provider thread cannot outlive the test.
struct ReleaseGuard {
    sync_senders: HashMap<String, std::sync::mpsc::Sender<()>>,
    async_releases: HashMap<String, Arc<tokio::sync::Notify>>,
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        for tx in self.sync_senders.values() {
            let _ = tx.send(());
        }
        for notify in self.async_releases.values() {
            notify.notify_one();
        }
    }
}

struct CountingSessionDriver {
    starts: Arc<AtomicUsize>,
}

#[async_trait]
impl SessionDriver for CountingSessionDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::unbounded_channel();
        let mut fields = HashMap::new();
        fields.insert(
            "plan".to_string(),
            ConfidentValue::deterministic(Value::Text("done".to_string())),
        );
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Number(0.9)),
        );
        let _ = tx.send(SessionDriverEvent::Completed {
            result: ConfidentValue::from_agent_result(fields),
        });
        Ok(SessionRuntimeHandle {
            external_session_id: Some("external-1".to_string()),
            process_id: Some(1),
            events: rx,
            controller: Arc::new(NoopSessionController),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        Ok(None)
    }
}

fn persisted_session_count(temp: &tempfile::TempDir) -> usize {
    let Ok(entries) = fs::read_dir(default_session_dir(temp.path())) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("json"))
        .count()
}

fn drained_started(started: &mut mpsc::UnboundedReceiver<String>) -> HashSet<String> {
    let mut labels = HashSet::new();
    while let Ok(label) = started.try_recv() {
        labels.insert(label);
    }
    labels
}

fn pool_dispatch_started(tracer: &Tracer, pool: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "pool_send" && value["pool"] == pool)
}

fn program_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn late_emit_provider(
    labels: &[&str],
) -> (
    Arc<ProviderRegistry>,
    mpsc::UnboundedReceiver<String>,
    ProviderGates,
) {
    let mut releases = HashMap::new();
    let mut sync_senders = HashMap::new();
    let mut async_releases = HashMap::new();
    for label in labels {
        if *label == "held" || *label == "helderr" {
            let (tx, rx) = std::sync::mpsc::channel();
            sync_senders.insert((*label).to_string(), tx);
            releases.insert((*label).to_string(), StageRelease::Sync(rx));
        } else {
            let notify = Arc::new(tokio::sync::Notify::new());
            async_releases.insert((*label).to_string(), notify.clone());
            releases.insert((*label).to_string(), StageRelease::Async(notify));
        }
    }
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(LateEmitProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    (
        Arc::new(registry),
        started_rx,
        ProviderGates {
            sync_senders,
            async_releases,
        },
    )
}

async fn wait_started(started: &mut mpsc::UnboundedReceiver<String>, expected: &[&str]) {
    let mut seen = HashSet::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while seen.len() < expected.len() {
            let label = started
                .recv()
                .await
                .expect("provider started channel closed");
            seen.insert(label);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stages did not reach the provider: {seen:?}"));
    for label in expected {
        assert!(
            seen.contains(*label),
            "missing started stage {label}: {seen:?}"
        );
    }
}

async fn start_server(
    executor: TaskExecutor,
    bus: SharedEventBus,
) -> (String, tokio::task::JoinHandle<()>) {
    let server = ForgeServer::new(executor, None).with_event_bus(bus);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server did not start");
    (format!("http://127.0.0.1:{port}"), server_handle)
}

async fn wait_owner_running(owner: &RunOwner, expected: usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while owner.running() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("owner running is {}, expected {expected}", owner.running()));
}

fn event_n(payload: &EventPayload) -> String {
    payload
        .fields
        .get("n")
        .map(|value| format!("{}", value.value))
        .unwrap_or_default()
}

fn item_emits(tracer: &Tracer) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| name == "event_emit" && value["event_name"] == "Item")
        .count()
}

fn said(tracer: &Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "say" && value["text"].as_str() == Some(text))
}

async fn wait_for_say(tracer: &Tracer, text: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !said(tracer, text) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for say {text:?}"));
}

async fn wait_for_agent_started(tracer: &Tracer, agent: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if tracer
                .captured_log()
                .iter()
                .any(|(name, value)| name == "AgentStarted" && value["agent"] == agent)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for agent {agent:?} to start"));
}

fn item_payload(n: f64) -> EventPayload {
    EventPayload {
        event_name: "Item".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::from([(
            "n".to_string(),
            ConfidentValue::deterministic(Value::Number(n)),
        )]),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_emit_after_the_endpoint_answered_publishes_nothing() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(ENDPOINT_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");
    assert!(
        rx.try_recv().is_err(),
        "nothing may be published before the held stage is released"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        rx.try_recv().is_err(),
        "a stage released after the endpoint answered published an event"
    );
    assert!(
        bus.read().await.overflow_error().is_none(),
        "an event after the endpoint answered recorded an overflow"
    );
    assert_eq!(
        item_emits(&tracer),
        0,
        "an event after the endpoint answered was traced as emitted"
    );
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_emit_with_a_full_inbox_publishes_and_records_no_overflow() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(ENDPOINT_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into("Item", "full", None, tx.clone());
    let mut prefill = item_payload(0.0);
    prefill.source_agent = "prefill".to_string();
    tx.try_send(prefill).expect("prefill full inbox");
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    let prefill = rx
        .try_recv()
        .expect("the prefilled event stays in the inbox");
    assert_eq!(prefill.source_agent, "prefill");
    assert!(
        rx.try_recv().is_err(),
        "a late stage delivered into the full inbox"
    );
    assert!(
        !tracer.captured_log().iter().any(|(name, value)| {
            name == "event_delivery_failed" && value["event_name"] == "Item"
        }),
        "a late stage attempted delivery to the full inbox"
    );
    assert_eq!(
        item_emits(&tracer),
        0,
        "a late stage traced an emit against the full inbox"
    );
    assert!(
        bus.read().await.overflow_error().is_none(),
        "a late stage recorded a bus overflow"
    );
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_request_on_the_same_server_publishes_normally() {
    let tracer = Tracer::with_capture();
    let source =
        format!("{ENDPOINT_FLOW}\nendpoint normal() -> Text\n  emit Item(n: 2)\n  give \"ok\"\n");
    let program = forge::parser::parse(&source).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let slow_base = base.clone();
    let slow = tokio::spawn(async move {
        reqwest::Client::new()
            .get(format!("{slow_base}/probe"))
            .send()
            .await
            .expect("slow request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let normal = client
        .get(format!("{base}/normal"))
        .send()
        .await
        .expect("normal request");
    assert_eq!(normal.status().as_u16(), 200);
    assert_eq!(normal.text().await.unwrap(), "ok");
    assert!(
        !slow.is_finished(),
        "the normal request must finish while the late flow is still waiting"
    );
    let published = rx
        .try_recv()
        .expect("the concurrent request must publish its event");
    assert_eq!(event_n(&published), "2");
    assert_eq!(item_emits(&tracer), 1);

    let response = tokio::time::timeout(Duration::from_secs(10), slow)
        .await
        .expect("the slow endpoint must answer")
        .expect("slow request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        rx.try_recv().is_err(),
        "the late stage published into the shared server's bus"
    );
    assert_eq!(
        item_emits(&tracer),
        1,
        "only the concurrent request emitted"
    );
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fn_main_run_sharing_the_bus_with_a_longer_lived_system_publishes_nothing_late() {
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let system_program = forge::parser::parse(OBSERVER_SYSTEM).expect("parse system");
    let system_decl = system_program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(system) => Some(system.clone()),
            _ => None,
        })
        .expect("system declaration");
    let runtime = SystemRuntime::new(
        &system_decl,
        &system_program,
        mock_providers(),
        Some(tracer.clone()),
        None,
    )
    .expect("system runtime")
    .with_shared_infrastructure(
        bus.clone(),
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new())),
    );
    let system = tokio::spawn(async move { runtime.start().await });
    wait_for_agent_started(&tracer, "observer").await;

    let program = forge::parser::parse(FN_MAIN_FLOW).expect("parse fn main");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let runner = executor.clone();
    let run = tokio::spawn(async move { runner.run().await });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let outcome = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the fn main run must answer")
        .expect("run task");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert_eq!(executor.outputs(), vec!["fallback"]);
    assert!(!said(&tracer, "got 1"), "the system received a late event");
    assert_eq!(item_emits(&tracer), 0);
    assert_eq!(
        bus.read().await.subscriber_count("Item"),
        1,
        "the longer-lived system stays subscribed"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "got 1"),
        "the late stage published into the shared bus"
    );
    assert_eq!(item_emits(&tracer), 0);
    assert!(bus.read().await.overflow_error().is_none());
    assert_eq!(
        bus.read().await.publish(&item_payload(2.0)),
        1,
        "the longer-lived system must still receive events"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the system must finish after retiring")
        .expect("system task");
    assert!(outcome.is_ok(), "system failed: {outcome:?}");
    assert!(
        said(&tracer, "got 2"),
        "the system did not publish normally"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_flow_stage_released_after_the_wave_publishes_nothing() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(NESTED_ENDPOINT_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        rx.try_recv().is_err(),
        "a nested flow stage released after the wave answered published an event"
    );
    assert_eq!(item_emits(&tracer), 0);
    assert!(bus.read().await.overflow_error().is_none());
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inline_call_inside_a_released_stage_publishes_nothing() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(INLINE_SPAWN_ENDPOINT_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        rx.try_recv().is_err(),
        "an inline child started after the wave answered published an event"
    );
    assert_eq!(item_emits(&tracer), 0);
    assert!(bus.read().await.overflow_error().is_none());
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_agent_spawned_in_a_stage_still_publishes_after_the_flow_returned() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(DETACHED_SYSTEM_FLOW).expect("parse");
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(system) => Some(system.clone()),
            _ => None,
        })
        .expect("system declaration");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held", "child"]);
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .expect("system runtime");
    let bus = runtime.event_bus().clone();
    let owner = runtime.run_owner().clone();
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let system = tokio::spawn(async move { runtime.start().await });

    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");
    wait_for_say(&tracer, "fallback").await;
    assert!(
        rx.try_recv().is_err(),
        "nothing may be published before the child is released"
    );
    assert_eq!(item_emits(&tracer), 0);

    gates.release("child");
    gates.release("held");
    let child_event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the detached child must publish after the flow returned")
        .expect("subscriber channel closed");
    assert_eq!(event_n(&child_event), "2");
    let outcome = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the system must finish after its agents retire")
        .expect("system task");
    assert!(outcome.is_ok(), "system failed: {outcome:?}");
    wait_owner_running(&owner, 0).await;

    assert!(
        rx.try_recv().is_err(),
        "the released stage published after the detached child's event"
    );
    assert_eq!(
        item_emits(&tracer),
        1,
        "only the detached child may publish"
    );
    assert!(bus.read().await.overflow_error().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn normal_flow_stages_emit_unchanged() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(NORMAL_FLOW).expect("parse");
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, mock_providers(), Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let response = reqwest::Client::new()
        .get(format!("{base}/run"))
        .send()
        .await
        .expect("normal flow request");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    wait_owner_running(&owner, 0).await;

    let mut n_values = HashSet::new();
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("both stages must publish")
            .expect("subscriber channel closed");
        n_values.insert(event_n(&event));
    }
    assert_eq!(n_values, HashSet::from(["1".to_string(), "2".to_string()]));
    assert!(rx.try_recv().is_err());
    assert_eq!(item_emits(&tracer), 2);
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_say_after_the_held_call_is_not_traced() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_SAY_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "late say"),
        "a statement after the held call in a released stage ran"
    );
    assert!(
        !tracer.captured_log().iter().any(|(name, _)| name == "say"),
        "a released stage said something"
    );
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_escalate_in_an_agent_flow_is_not_recorded() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_ESCALATE_FLOW).expect("parse");
    let host_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) if agent.name.node == "host" => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("host agent declaration");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let owner = RunOwner::new();
    let agent = AgentProcess::new(
        host_decl,
        None,
        providers,
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    )
    .with_run_owner(owner.clone());
    let context = agent.context().clone();
    let dispatch = tokio::spawn(async move { agent.dispatch("start", HashMap::new()).await });

    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");
    let outcome = tokio::time::timeout(Duration::from_secs(10), dispatch)
        .await
        .expect("the handler must return")
        .expect("dispatch task");
    outcome.expect("handler dispatch");
    assert!(
        said(&tracer, "fallback"),
        "the handler must catch the refusal"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        context.lock().unwrap().event_sink.escalations.is_empty(),
        "a released stage recorded an escalation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn try_after_the_held_call_cannot_catch_the_refusal_and_say() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(TRY_LATE_SAY_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "late"),
        "the statement after a caught refusal said its fallback"
    );
    assert!(
        !tracer.captured_log().iter().any(|(name, _)| name == "say"),
        "a released stage said something"
    );
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn correlated_emit_with_a_held_argument_starts_no_agent_and_publishes_nothing() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(CORRELATED_LATE_ARGUMENT_EMIT).expect("parse");
    let target_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) if agent.name.node == "target" => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("target agent declaration");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("late_emit.redb")).expect("storage"));
    storage
        .upsert_correlation("target", "n", "stage answer", "target")
        .expect("seed correlation row");
    let owner = RunOwner::new();
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([(
                "target".to_string(),
                AgentBlueprint {
                    decl: target_decl,
                    states: None,
                    program: program.clone(),
                    registry: providers.clone(),
                    tracer: Some(tracer.clone()),
                    skill_executor: None,
                    source: None,
                },
            )])),
            registry.clone(),
            bus.clone(),
            Some(storage.clone()),
            None,
        )
        .with_run_owner(owner.clone()),
    );
    let driver = CorrelationDriver::new(
        storage,
        vec![CorrelationRegistration {
            agent_alias: "target".into(),
            event_type: "Item".into(),
            field_name: "n".into(),
            mode: ScheduleMode::Wake,
            emit: None,
        }],
    );
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_correlation(driver, lifecycle)
        .with_stdout_echo(false);
    let (base, server_handle) = start_server(executor, bus.clone()).await;

    let client = reqwest::Client::new();
    let request = tokio::spawn(async move {
        client
            .get(format!("{base}/probe"))
            .send()
            .await
            .expect("request")
    });
    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(rx.try_recv().is_err(), "a released emit published an event");
    assert_eq!(item_emits(&tracer), 0);
    assert!(
        !tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "correlation_hit"
                || (name == "AgentStarted" && value["agent"] == "target")),
        "a released emit woke a correlated agent"
    );
    assert!(!said(&tracer, "target started"), "the correlated agent ran");
    assert_eq!(
        registry.read().await.len(),
        0,
        "the correlated agent was registered"
    );
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_held_spawn_alias_starts_no_child() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_SPAWN_FLOW).expect("parse");
    let host_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) if agent.name.node == "host" => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("host agent declaration");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let agent = AgentProcess::new(
        host_decl,
        None,
        providers,
        Some(tracer.clone()),
        program,
        None,
        Some(registry.clone()),
        None,
    )
    .with_run_owner(owner.clone());
    let dispatch = tokio::spawn(async move { agent.dispatch("start", HashMap::new()).await });

    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");
    let outcome = tokio::time::timeout(Duration::from_secs(10), dispatch)
        .await
        .expect("the handler must return while the stage is held")
        .expect("dispatch task");
    outcome.expect("handler dispatch");
    assert!(
        said(&tracer, "fallback"),
        "the handler must catch the flow failure"
    );
    assert!(
        !said(&tracer, "child started"),
        "a child started before the held stage was released"
    );
    assert_eq!(
        registry.read().await.len(),
        0,
        "a child was registered before the held stage was released"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "child started"),
        "a held late stage spawned and started a child"
    );
    assert_eq!(
        registry.read().await.len(),
        0,
        "a held late stage left a registry entry behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_held_session_prompt_starts_no_session() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_SESSION_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let temp = tempfile::tempdir().expect("tempdir");
    let manager = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    let starts = Arc::new(AtomicUsize::new(0));
    manager.register_driver(
        "fake",
        Arc::new(CountingSessionDriver {
            starts: starts.clone(),
        }),
    );
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_session_manager(manager)
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "held"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));
    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "a session started before the held stage was released"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "a held late stage started a session"
    );
    assert_eq!(
        persisted_session_count(&temp),
        0,
        "a held late stage stored a session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_held_pool_argument_starts_no_worker() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_POOL_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "held"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));
    assert!(
        !said(&tracer, "worker-ran"),
        "a pool worker ran before the held stage was released"
    );

    gates.release("held");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "worker-ran"),
        "a held late stage started a pool worker"
    );
    assert!(
        !pool_dispatch_started(&tracer, "workers"),
        "a held late stage began the pool dispatch"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_try_or_does_not_evaluate_the_fallback() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_TRY_FALLBACK_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held", "child"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "held"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));

    gates.release("held");
    gates.release("child");
    wait_owner_running(&owner, 0).await;

    let labels = drained_started(&mut started);
    assert!(
        !labels.contains("child"),
        "the fallback of a late stage refusal started a model call: {labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_emit_remaining_argument_starts_no_model_call() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(LATE_EMIT_REMAINING_ARG_FLOW).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "held", "child"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "held"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));

    gates.release("held");
    gates.release("child");
    wait_owner_running(&owner, 0).await;

    let labels = drained_started(&mut started);
    assert!(
        !labels.contains("child"),
        "a remaining emit argument of a late stage started a model call: {labels:?}"
    );
}

struct FnMainFlowRun {
    tracer: Tracer,
    gates: ProviderGates,
    _release: ReleaseGuard,
    started: mpsc::UnboundedReceiver<String>,
    owner: RunOwner,
}

async fn start_held_fn_main_flow(
    src: &str,
    labels: &[&str],
    storage: Option<Arc<ForgeStorage>>,
) -> FnMainFlowRun {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(src).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(labels);
    let release = gates.guard();
    let owner = RunOwner::new();
    let mut executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    if let Some(storage) = storage {
        executor = executor.with_storage(storage);
    }
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "held"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));
    FnMainFlowRun {
        tracer,
        gates,
        _release: release,
        started,
        owner,
    }
}

struct AgentFlowRun {
    gates: ProviderGates,
    _release: ReleaseGuard,
    owner: RunOwner,
    context: Arc<std::sync::Mutex<AgentContext>>,
}

async fn start_held_agent_flow(
    src: &str,
    labels: &[&str],
    storage: Option<Arc<ForgeStorage>>,
) -> AgentFlowRun {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(src).expect("parse");
    let host_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) if agent.name.node == "host" => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("host agent declaration");
    let (providers, mut started, gates) = late_emit_provider(labels);
    let release = gates.guard();
    let owner = RunOwner::new();
    let agent = AgentProcess::new(
        host_decl,
        None,
        providers,
        Some(tracer.clone()),
        program,
        storage,
        None,
        None,
    )
    .with_run_owner(owner.clone());
    let context = agent.context().clone();
    let dispatch = tokio::spawn(async move { agent.dispatch("start", HashMap::new()).await });

    wait_started(&mut started, &["fail", "held"]).await;
    gates.release("fail");
    let outcome = tokio::time::timeout(Duration::from_secs(10), dispatch)
        .await
        .expect("the handler must return while the stage is held")
        .expect("dispatch task");
    outcome.expect("handler dispatch");
    assert!(said(&tracer, "fallback"));
    AgentFlowRun {
        gates,
        _release: release,
        owner,
        context,
    }
}

enum HeldOperandCase {
    ReasonInReason,
    Exec,
    Command,
    Learn,
    DataStore,
    PersistentMemory,
    Say,
    Retire,
}

async fn run_held_operand_case(case: HeldOperandCase) {
    match case {
        HeldOperandCase::ReasonInReason => {
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "outer {reason "held probe"}"
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#;
            let mut run = start_held_fn_main_flow(src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            let labels = drained_started(&mut run.started);
            assert!(
                !labels.contains("child"),
                "reason in reason started the outer model call: {labels:?}"
            );
        }
        HeldOperandCase::Exec => {
            let temp = tempfile::tempdir().expect("tempdir");
            let marker = temp.path().join("exec.marker");
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = exec "echo {reason "held probe"} > __MARKER__"
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#
            .replace("__MARKER__", &program_path(&marker));
            let run = start_held_fn_main_flow(&src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            assert!(
                !run.tracer
                    .captured_log()
                    .iter()
                    .any(|(name, _)| name == "exec_call"),
                "a held exec operand started the command"
            );
            #[cfg(not(windows))]
            assert!(!marker.exists(), "a held exec operand wrote its output");
        }
        HeldOperandCase::Command => {
            let temp = tempfile::tempdir().expect("tempdir");
            let marker = temp.path().join("command.marker");
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = command "echo {reason "held probe"} > __MARKER__"
    give result

fn main
  result = try twostage() or "fallback"
  say result
"#
            .replace("__MARKER__", &program_path(&marker));
            let run = start_held_fn_main_flow(&src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            assert!(
                !run.tracer
                    .captured_log()
                    .iter()
                    .any(|(name, _)| name == "command_call"),
                "a held command operand started the command"
            );
            #[cfg(not(windows))]
            assert!(!marker.exists(), "a held command operand wrote its output");
        }
        HeldOperandCase::Learn => {
            let temp = tempfile::tempdir().expect("tempdir");
            let store_path = temp.path().join("knowledge");
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    learn "{reason "held probe"}"
    give "late"

agent host
  knowledge store: "__STORE__"
  on start
    result = try twostage() or "fallback"
    say result
"#
            .replace("__STORE__", &program_path(&store_path));
            let run = start_held_agent_flow(&src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            let entries = {
                let ctx = run.context.lock().unwrap();
                let store = ctx
                    .knowledge_store
                    .as_ref()
                    .expect("host has a knowledge store")
                    .clone();
                drop(ctx);
                let len = store.lock().unwrap().export_entries().len();
                len
            };
            assert_eq!(entries, 0, "a held learn operand wrote an entry");
            assert!(
                !store_path.join("knowledge.json").exists(),
                "a held learn operand persisted the knowledge store"
            );
        }
        HeldOperandCase::DataStore => {
            let temp = tempfile::tempdir().expect("tempdir");
            let storage =
                Arc::new(ForgeStorage::open(&temp.path().join("late.redb")).expect("storage"));
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    data.store("late-key", "{reason "held probe"}")
    give "late"

fn main
  result = try twostage() or "fallback"
  say result
"#;
            let run =
                start_held_fn_main_flow(src, &["fail", "held", "child"], Some(storage.clone()))
                    .await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            assert!(
                storage.get("late-key").expect("storage read").is_none(),
                "a held data.store operand wrote the key"
            );
        }
        HeldOperandCase::PersistentMemory => {
            let temp = tempfile::tempdir().expect("tempdir");
            let storage =
                Arc::new(ForgeStorage::open(&temp.path().join("memory.redb")).expect("storage"));
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    memory.note = "{reason "held probe"}"
    give "late"

agent host
  memory persistent
    note: Text
  on start
    result = try twostage() or "fallback"
    say result
"#;
            let run =
                start_held_agent_flow(src, &["fail", "held", "child"], Some(storage.clone())).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            let stored = storage
                .get("agent:host:memory")
                .expect("storage read")
                .expect("host memory persisted");
            assert!(
                !stored.contains("stage answer"),
                "a held memory assignment updated persistent memory: {stored}"
            );
        }
        HeldOperandCase::Say => {
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    say "{reason "held probe"}"
    give "late"

fn main
  result = try twostage() or "fallback"
  say result
"#;
            let run = start_held_fn_main_flow(src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            assert!(
                !said(&run.tracer, "stage answer"),
                "a held say printed its value"
            );
        }
        HeldOperandCase::Retire => {
            let temp = tempfile::tempdir().expect("tempdir");
            let store_path = temp.path().join("knowledge");
            let marker_prefix = temp.path().join("retire-");
            let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    retire
      with knowledge export: "__MARKER__{reason "held probe"}"
    give "late"

agent host
  knowledge store: "__STORE__"
  on start
    result = try twostage() or "fallback"
    say result
"#
            .replace("__MARKER__", &program_path(&marker_prefix))
            .replace("__STORE__", &program_path(&store_path));
            let run = start_held_agent_flow(&src, &["fail", "held", "child"], None).await;
            run.gates.release("held");
            run.gates.release("child");
            wait_owner_running(&run.owner, 0).await;
            let exported = fs::read_dir(temp.path())
                .expect("read tempdir")
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("retire-"));
            assert!(!exported, "a held retire carried out its export");
        }
    }
}

/// The held expression ends the statement: no outer model call, command,
/// knowledge write, store write, persistent memory write, say or retire
/// follows it after the wave has closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_held_operand_ends_the_statement() {
    for case in [
        HeldOperandCase::ReasonInReason,
        HeldOperandCase::Exec,
        HeldOperandCase::Command,
        HeldOperandCase::Learn,
        HeldOperandCase::DataStore,
        HeldOperandCase::PersistentMemory,
        HeldOperandCase::Say,
        HeldOperandCase::Retire,
    ] {
        run_held_operand_case(case).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_held_error_does_not_evaluate_argumentless_fallback() {
    let tracer = Tracer::with_capture();
    let src = r#"use
  llm.reason

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = try reason "helderr probe" or workers.send()
    give result

task Worker
  needs input: Text
  gives Text
  do
    say "worker-ran"
    give "worker answer"

pool workers
  workers: Worker * 1
  strategy: fastest

fn main
  result = try twostage() or "fallback"
  say result
"#;
    let program = forge::parser::parse(src).expect("parse");
    let (providers, mut started, gates) = late_emit_provider(&["fail", "helderr"]);
    let _release = gates.guard();
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            wait_started(&mut started, &["fail", "helderr"]).await;
            gates.release("fail");
        };
        tokio::join!(executor.run(), orchestrate)
    })
    .await
    .expect("fn main must return while the stage is held");
    assert!(outcome.is_ok(), "fn main failed: {outcome:?}");
    assert!(said(&tracer, "fallback"));

    gates.release("helderr");
    wait_owner_running(&owner, 0).await;

    assert!(
        !said(&tracer, "worker-ran"),
        "an argumentless fallback started a pool worker"
    );
    assert!(
        !pool_dispatch_started(&tracer, "workers"),
        "an argumentless fallback began the pool dispatch"
    );
}
