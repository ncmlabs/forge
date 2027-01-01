//! Issue #737: a wake of a supervised agent goes through its warden.
//!
//! These tests run the real server wiring with the mock provider and explicit
//! synchronisation conditions only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::server_wiring::wire_server;
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::system::SystemShutdownHandle;
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::SharedWardenSnapshots;
use forge::tracer::Tracer;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

const SCHEDULE_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Wake
  n: Number

event Crash
  n: Number

agent worker
  schedule check
    when: every 1s
    precision: high
    mode: wake
    emit: Wake
  subscribe Init
  subscribe Crash
  on Init(n: Number)
    retire
  on Wake(n: Number)
    say "handled"
  on Crash(n: Number)
    requires n < 0 on fail: crash
    say "alive"

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_schedule
  use
    w: worker
    s: starter

endpoint crash() -> Text
  emit Crash(n: 1)
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

const CORRELATION_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Inbound
  thread_ts: Text
  text: Text

event Wake
  thread_ts: Text
  text: Text

event Crash
  n: Number

agent worker
  memory persistent
    thread_ts: Text
  correlate on Inbound.thread_ts
    mode: wake
    emit: Wake
  subscribe Init
  subscribe Crash
  on Init(n: Number)
    retire
  on Wake(thread_ts: Text, text: Text)
    say "handled"
  on Crash(n: Number)
    requires n < 0 on fail: crash
    say "alive"

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_correlation
  use
    w: worker
    s: starter

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1", text: "hello")
  give "ok"

endpoint crash() -> Text
  emit Crash(n: 1)
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

const WEBHOOK_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Wake
  n: Number

event Crash
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  subscribe Init
  subscribe Crash
  on Init(n: Number)
    retire
  on Wake(n: Number)
    say "handled"
  on Crash(n: Number)
    requires n < 0 on fail: crash
    say "alive"

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_webhook
  use
    w: worker
    s: starter

endpoint crash() -> Text
  emit Crash(n: 1)
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

const ESCALATED_SOURCE: &str = r#"#! boundary: server

event Wake
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  on start
    requires 1 == 2 on fail: crash
  on Wake(n: Number)
    say "handled"

warden boss
  manages [worker]
  on crash: escalate, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_escalated
  use
    w: worker

endpoint health() -> Text
  give "ok"
"#;

const RESTARTING_SOURCE: &str = r#"#! boundary: server

event Wake
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  on start
    requires 1 == 2 on fail: crash
  on Wake(n: Number)
    say "handled"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_restarting
  use
    w: worker

endpoint health() -> Text
  give "ok"
"#;

const IDLE_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Wake
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  subscribe Init
  on Init(n: Number)
    retire
  on Wake(n: Number)
    say "handled"

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system idle_warden
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const RETIRE_ON_START_SOURCE: &str = r#"#! boundary: server

event Wake
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  on start
    retire
  on Wake(n: Number)
    say "handled"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_retire_on_start
  use
    w: worker

endpoint health() -> Text
  give "ok"
"#;

const WEBHOOK_MEMORY_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Wake
  n: Number

agent worker
  memory persistent
    note: Text
  webhook flip
    mode: wake
    emit: Wake
  subscribe Init
  on Init(n: Number)
    retire
  on Wake(n: Number)
    say "handled"

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_webhook_memory
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const SCHEDULE_MEMORY_SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Wake
  n: Number

agent worker
  memory persistent
    note: Text
  schedule check
    when: every 1s
    precision: high
    mode: wake
    emit: Wake
  subscribe Init
  on Init(n: Number)
    retire
  on Wake(n: Number)
    say "handled"
    retire

agent starter
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_schedule_memory
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const CRASH_RESTART_RETIRE_WAKE_SOURCE: &str = r#"#! boundary: server

event Wake
  n: Number

event Crash
  n: Number

event Retire
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Wake
  subscribe Crash
  subscribe Retire
  on Wake(n: Number)
    say "handled"
  on Crash(n: Number)
    requires n < 0 on fail: crash
    say "alive"
  on Retire(n: Number)
    retire

warden boss
  manages [worker]
  on crash: restart, self
    after 2: escalate
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system wake_after_crash
  use
    w: worker

endpoint crash() -> Text
  emit Crash(n: 1)
  give "ok"

endpoint retire_worker() -> Text
  emit Retire(n: 1)
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

fn seed_note_memory(storage: &SharedStorage, agent: &str, text: &str) {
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

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

struct TestServer {
    base: String,
    client: reqwest::Client,
    tracer: Tracer,
    registry: SharedInstanceRegistry,
    snapshots: SharedWardenSnapshots,
    events_rx: broadcast::Receiver<String>,
    system_owner: RunOwner,
    system_shutdown: SystemShutdownHandle,
    system_run: Option<tokio::task::JoinHandle<()>>,
    server_task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn post_wake(
        &self,
        agent: &str,
        trigger: &str,
        secret: &str,
        body: &[u8],
    ) -> reqwest::Response {
        let signature = format!("sha256={}", hmac_hex(secret, body));
        self.client
            .post(format!("{}/wake/{agent}/{trigger}", self.base))
            .header("Content-Type", "application/json")
            .header("X-Hub-Signature-256", signature)
            .body(body.to_vec())
            .send()
            .await
            .expect("wake request")
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{}", self.base, path))
            .send()
            .await
            .expect("GET request")
    }

    async fn stop(mut self) {
        self.server_task.abort();
        let _ = self.server_task.await;
        if let Some(run) = self.system_run.as_ref() {
            if !run.is_finished() {
                self.system_shutdown
                    .request_stop(tokio::time::Instant::now() + Duration::from_secs(1));
            }
        }
        if let Some(run) = self.system_run.take() {
            wait_for("system to stop", || async { run.is_finished() }).await;
            let _ = run.await;
        }
    }
}

async fn start_server(source: &str, storage: SharedStorage) -> TestServer {
    let config = ForgeConfig::default_mock_config();
    let program = forge::parser::parse(source).expect("source must parse");
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock provider registry"));
    let tracer = Tracer::with_capture();
    let (events_tx, events_rx) = broadcast::channel(256);
    let event_bus =
        EventBus::new_shared_with_capacity(Some(tracer.clone()), config.inbox_capacity());
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let snapshots: SharedWardenSnapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_config(config.clone())
        .with_storage(storage.clone())
        .with_stdout_echo(false);
    let mut wired = wire_server(
        executor,
        &config,
        event_bus,
        events_tx,
        registry.clone(),
        snapshots.clone(),
        Some(storage.clone()),
        Some(storage),
        None,
        None,
    )
    .await;
    let system_owner = wired
        .stop
        .owners
        .last()
        .expect("system owner")
        .owner
        .clone();
    let system_shutdown = wired.stop.system.clone().expect("system shutdown handle");
    let system_run = wired.system_run.take();
    let router = wired.server.build_router();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let port = listener.local_addr().expect("listener addr").port();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    TestServer {
        base: format!("http://127.0.0.1:{port}"),
        client: reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client"),
        tracer,
        registry,
        snapshots,
        events_rx,
        system_owner,
        system_shutdown,
        system_run,
        server_task,
    }
}

async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if check().await {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::task::yield_now().await;
    }
}

async fn next_event(rx: &mut broadcast::Receiver<String>, needle: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match rx.try_recv() {
            Ok(payload) if payload.contains(needle) => return payload,
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for event containing {needle}"
                );
                tokio::task::yield_now().await;
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                panic!("event channel closed before {needle}")
            }
            Err(broadcast::error::TryRecvError::Lagged(n)) => {
                panic!("event channel lagged by {n}")
            }
        }
    }
}

fn agent_starts(tracer: &Tracer, agent: &str) -> Vec<(String, u64, Option<String>)> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, value)| name == "AgentStarted" && value["agent"] == agent)
        .map(|(_, value)| {
            (
                value["instance_id"]
                    .as_str()
                    .expect("AgentStarted carries instance_id")
                    .to_string(),
                value["attempt"]
                    .as_u64()
                    .expect("AgentStarted carries attempt"),
                value["previous_instance_id"].as_str().map(str::to_string),
            )
        })
        .collect()
}

fn says(tracer: &Tracer, text: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| name == "say" && value["text"] == text)
        .count()
}

fn crash_actions(tracer: &Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| {
            name == "ward_action" && value["failure_type"] == "Crash" && value["agent"] == agent
        })
        .count()
}

async fn wait_initial_retired(server: &TestServer) {
    wait_for(
        "initial worker to retire and the warden to go idle",
        || async {
            let registry = server.registry.read().await;
            let snapshots = server.snapshots.read().await;
            registry.find_by_name("worker").is_empty()
                && registry.find_by_name("starter").is_empty()
                && snapshots
                    .iter()
                    .any(|snapshot| snapshot.name == "boss" && snapshot.managed_agents.is_empty())
        },
    )
    .await;
}

async fn assert_wake_revives_and_crash_restarts<Fut>(server: TestServer, trigger_wake: Option<Fut>)
where
    Fut: std::future::Future<Output = reqwest::Response>,
{
    wait_initial_retired(&server).await;
    let initial = agent_starts(&server.tracer, "worker");
    assert_eq!(initial.len(), 1, "initial supervised spawn: {initial:?}");
    let initial_id = initial[0].0.clone();

    if let Some(trigger) = trigger_wake {
        let wake_response = trigger.await;
        assert!(
            wake_response.status().is_success(),
            "wake failed: {}",
            wake_response.status()
        );
    }
    wait_for("the woken supervised agent to handle its event", || async {
        says(&server.tracer, "handled") >= 1
    })
    .await;
    wait_for("the woken worker to be registered once", || async {
        server.registry.read().await.find_by_name("worker").len() == 1
    })
    .await;

    let starts = agent_starts(&server.tracer, "worker");
    assert_eq!(starts.len(), 2, "one wake-created instance: {starts:?}");
    let woken = starts[1].clone();
    assert_eq!(woken.1, 1, "a wake starts attempt 1: {starts:?}");
    assert_eq!(woken.2, None, "a wake starts a fresh lineage: {starts:?}");
    assert_ne!(woken.0, initial_id);

    let crash = server.get("/crash").await;
    assert_eq!(crash.status().as_u16(), 200);
    wait_for("the warden to restart the crashed agent", || async {
        agent_starts(&server.tracer, "worker")
            .last()
            .is_some_and(|start| start.1 == 2)
    })
    .await;
    let starts = agent_starts(&server.tracer, "worker");
    let restarted = starts.last().expect("restarted instance");
    assert_eq!(restarted.1, 2, "crash restart is attempt 2: {starts:?}");
    assert_eq!(
        restarted.2.as_deref(),
        Some(woken.0.as_str()),
        "attempt 2 chains to the woken attempt 1: {starts:?}"
    );
    assert!(
        crash_actions(&server.tracer, "worker") >= 1,
        "the crash went through the warden policy"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_wake_revives_retired_supervised_agent_and_crash_restarts_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("schedule.redb")).expect("open storage"));
    let server = start_server(SCHEDULE_SOURCE, storage).await;
    wait_for("the initial supervised worker to start", || async {
        !agent_starts(&server.tracer, "worker").is_empty()
    })
    .await;
    let initial_id = agent_starts(&server.tracer, "worker")[0].0.clone();
    wait_for(
        "the schedule to wake a fresh supervised instance",
        || async {
            agent_starts(&server.tracer, "worker")
                .iter()
                .any(|start| start.0 != initial_id && start.1 == 1 && start.2.is_none())
        },
    )
    .await;
    let woken = agent_starts(&server.tracer, "worker")
        .into_iter()
        .find(|start| start.0 != initial_id)
        .expect("wake-created worker");
    assert_eq!(woken.1, 1, "a wake starts attempt 1");
    assert_eq!(woken.2, None, "a wake starts a fresh lineage");
    wait_for(
        "the woken instance to handle the schedule event",
        || async {
            server.tracer.captured_log().iter().any(|(name, value)| {
                name == "HandlerCompleted"
                    && value["handler"] == "Wake"
                    && value["instance_id"] == woken.0
                    && value["status"] == "success"
            })
        },
    )
    .await;

    let crash = server.get("/crash").await;
    assert_eq!(crash.status().as_u16(), 200);
    wait_for("the warden to restart the crashed agent", || async {
        agent_starts(&server.tracer, "worker")
            .last()
            .is_some_and(|start| start.1 == 2)
    })
    .await;
    let starts = agent_starts(&server.tracer, "worker");
    let restarted = starts.last().expect("restarted instance");
    assert_eq!(restarted.1, 2, "crash restart is attempt 2: {starts:?}");
    assert_eq!(
        restarted.2.as_deref(),
        Some(woken.0.as_str()),
        "attempt 2 chains to the woken attempt 1: {starts:?}"
    );
    assert!(
        crash_actions(&server.tracer, "worker") >= 1,
        "the crash went through the warden policy"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correlation_wake_revives_retired_supervised_agent_and_crash_restarts_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("correlation.redb")).expect("open storage"));
    storage
        .upsert_correlation("worker", "thread_ts", "T1", "worker")
        .expect("seed correlation");
    let server = start_server(CORRELATION_SOURCE, storage).await;
    let base = server.base.clone();
    let client = server.client.clone();
    assert_wake_revives_and_crash_restarts(
        server,
        Some(async move {
            client
                .get(format!("{base}/trigger"))
                .send()
                .await
                .expect("trigger request")
        }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_wake_revives_retired_supervised_agent_and_crash_restarts_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("webhook.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let server = start_server(WEBHOOK_SOURCE, storage).await;
    let base = server.base.clone();
    let client = server.client.clone();
    assert_wake_revives_and_crash_restarts(
        server,
        Some(async move {
            let body = br#"{"n":1}"#;
            let signature = format!("sha256={}", hmac_hex("secret", body));
            client
                .post(format!("{base}/wake/worker/flip"))
                .header("Content-Type", "application/json")
                .header("X-Hub-Signature-256", signature)
                .body(body.to_vec())
                .send()
                .await
                .expect("wake request")
        }),
    )
    .await;
}

#[tokio::test]
async fn retire_on_start_agent_is_started_once_per_wake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        ForgeStorage::open(&dir.path().join("retire-on-start.redb")).expect("open storage"),
    );
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let server = start_server(RETIRE_ON_START_SOURCE, storage).await;
    wait_initial_retired(&server).await;
    let starts_before = agent_starts(&server.tracer, "worker").len();
    assert_eq!(starts_before, 1, "initial supervised spawn");

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 202);
    wait_for("the woken worker to start", || async {
        agent_starts(&server.tracer, "worker").len() > starts_before
    })
    .await;
    wait_for(
        "the woken worker to retire and the warden to go idle",
        || async {
            let registry = server.registry.read().await;
            let snapshots = server.snapshots.read().await;
            registry.find_by_name("worker").is_empty()
                && snapshots
                    .iter()
                    .any(|snapshot| snapshot.name == "boss" && snapshot.managed_agents.is_empty())
        },
    )
    .await;

    assert_eq!(
        agent_starts(&server.tracer, "worker").len(),
        starts_before + 1,
        "one wake starts one instance even when `on start` retires it"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_reports_a_supervised_wake_as_rehydrated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        ForgeStorage::open(&dir.path().join("webhook-memory.redb")).expect("open storage"),
    );
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    seed_note_memory(&storage, "worker", "kept");
    let mut server = start_server(WEBHOOK_MEMORY_SOURCE, storage).await;
    wait_initial_retired(&server).await;

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 202);
    let event = next_event(&mut server.events_rx, "webhook_received").await;
    let payload: serde_json::Value = serde_json::from_str(&event).expect("event json");
    assert_eq!(
        payload["rehydrated"],
        serde_json::json!(true),
        "a supervised wake reports the instance as rehydrated: {payload}"
    );
    wait_for("the woken worker to handle its event", || async {
        says(&server.tracer, "handled") >= 1
    })
    .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_reports_restored_keys_for_a_supervised_wake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(
        ForgeStorage::open(&dir.path().join("schedule-memory.redb")).expect("open storage"),
    );
    seed_note_memory(&storage, "worker", "kept");
    let server = start_server(SCHEDULE_MEMORY_SOURCE, storage).await;

    wait_for(
        "a supervised schedule wake naming its restored memory key",
        || async {
            server.tracer.captured_log().iter().any(|(name, value)| {
                name == "schedule_rehydrated"
                    && value["memory_keys_restored"]
                        .as_array()
                        .is_some_and(|keys| keys.iter().any(|key| key == "note"))
            })
        },
    )
    .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_starts_with_a_clean_retry_count_after_crash_restart_retire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("clean-retry.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let server = start_server(CRASH_RESTART_RETIRE_WAKE_SOURCE, storage).await;
    wait_for("the initial supervised worker to start", || async {
        agent_starts(&server.tracer, "worker").len() == 1
    })
    .await;
    let initial_id = agent_starts(&server.tracer, "worker")[0].0.clone();

    let crash = server.get("/crash").await;
    assert_eq!(crash.status().as_u16(), 200);
    wait_for("the crashed worker to restart as attempt 2", || async {
        agent_starts(&server.tracer, "worker")
            .last()
            .is_some_and(|start| start.1 == 2 && start.2.as_deref() == Some(initial_id.as_str()))
    })
    .await;

    let retire = server.get("/retire_worker").await;
    assert_eq!(retire.status().as_u16(), 200);
    wait_for("the retired worker to leave supervision", || async {
        let registry = server.registry.read().await;
        let snapshots = server.snapshots.read().await;
        registry.find_by_name("worker").is_empty()
            && snapshots
                .iter()
                .any(|snapshot| snapshot.name == "boss" && snapshot.managed_agents.is_empty())
    })
    .await;

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 202);
    wait_for("the wake to start a fresh attempt 1", || async {
        agent_starts(&server.tracer, "worker")
            .last()
            .is_some_and(|start| start.1 == 1 && start.2.is_none())
    })
    .await;
    let woken = agent_starts(&server.tracer, "worker")
        .last()
        .expect("woken instance")
        .clone();
    let starts_before_crash = agent_starts(&server.tracer, "worker").len();

    let crash = server.get("/crash").await;
    assert_eq!(crash.status().as_u16(), 200);
    wait_for(
        "the woken work's crash to restart instead of escalating",
        || async {
            agent_starts(&server.tracer, "worker").len() > starts_before_crash
                && agent_starts(&server.tracer, "worker")
                    .last()
                    .is_some_and(|start| {
                        start.1 == 2 && start.2.as_deref() == Some(woken.0.as_str())
                    })
        },
    )
    .await;
    assert!(
        server
            .snapshots
            .read()
            .await
            .iter()
            .all(|snapshot| snapshot.degraded_agents.is_empty()),
        "the woken work's first crash must restart, not escalate"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_refuses_escalated_agent_with_todays_status_and_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("escalated.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let mut server = start_server(ESCALATED_SOURCE, storage).await;
    wait_for("the warden to escalate the worker", || async {
        server
            .snapshots
            .read()
            .await
            .iter()
            .any(|snapshot| snapshot.name == "boss" && snapshot.degraded_agents == ["worker"])
    })
    .await;
    let starts_before = agent_starts(&server.tracer, "worker").len();

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 500);
    assert_eq!(response.text().await.expect("body"), "rehydrate failed");
    let event = next_event(&mut server.events_rx, "webhook_rehydrate_failed").await;
    let payload: serde_json::Value = serde_json::from_str(&event).expect("event json");
    let reason = payload["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("Escalated") && reason.contains("worker"),
        "escalated refusal text was lost: {reason}"
    );
    assert_eq!(
        agent_starts(&server.tracer, "worker").len(),
        starts_before,
        "a refused wake must not start an instance"
    );
    assert!(server
        .registry
        .read()
        .await
        .find_by_name("worker")
        .is_empty());
    server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn webhook_refuses_restarting_agent_with_503_and_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("restarting.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");

    let freeze = Arc::new(AtomicBool::new(true));
    let freeze_task = {
        let freeze = freeze.clone();
        tokio::spawn(async move {
            while freeze.load(Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        })
    };

    let mut server = start_server(RESTARTING_SOURCE, storage).await;
    wait_for("the worker to be waiting for its restart", || async {
        let starts = agent_starts(&server.tracer, "worker");
        let registry = server.registry.read().await;
        let snapshots = server.snapshots.read().await;
        starts.len() >= 2
            && registry.find_by_name("worker").is_empty()
            && snapshots.iter().any(|snapshot| {
                snapshot.name == "boss"
                    && snapshot.managed_agents == ["worker"]
                    && snapshot
                        .retry_counts
                        .get("worker:Crash")
                        .copied()
                        .unwrap_or(0)
                        >= 2
            })
    })
    .await;
    let starts_before = agent_starts(&server.tracer, "worker").len();

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 503);
    let body = response.text().await.expect("body");
    assert_eq!(body, "agent 'worker' is restarting and cannot be woken yet");
    let event = next_event(&mut server.events_rx, "webhook_rehydrate_failed").await;
    let payload: serde_json::Value = serde_json::from_str(&event).expect("event json");
    let reason = payload["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("Restarting") && reason.contains("worker"),
        "restarting refusal text was lost: {reason}"
    );
    assert_eq!(
        agent_starts(&server.tracer, "worker").len(),
        starts_before,
        "a refused wake must not start an instance"
    );

    server.stop().await;
    freeze.store(false, Ordering::Relaxed);
    let _ = freeze_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_wakes_at_once_create_one_instance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("concurrent.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let server = start_server(WEBHOOK_SOURCE, storage).await;
    wait_initial_retired(&server).await;
    let starts_before = agent_starts(&server.tracer, "worker").len();

    let client = server.client.clone();
    let base = server.base.clone();
    let send = |n: i64| {
        let client = client.clone();
        let base = base.clone();
        async move {
            let body = format!(r#"{{"n":{n}}}"#);
            let signature = format!("sha256={}", hmac_hex("secret", body.as_bytes()));
            client
                .post(format!("{base}/wake/worker/flip"))
                .header("Content-Type", "application/json")
                .header("X-Hub-Signature-256", signature)
                .body(body.into_bytes())
                .send()
                .await
                .expect("wake request")
        }
    };
    let (first, second) = tokio::join!(send(1), send(2));
    assert_eq!(first.status().as_u16(), 202);
    assert_eq!(second.status().as_u16(), 202);

    wait_for("both wake events handled by the one instance", || async {
        says(&server.tracer, "handled") >= 2
    })
    .await;
    wait_for("the woken worker to be registered", || async {
        server.registry.read().await.find_by_name("worker").len() == 1
    })
    .await;
    let starts = agent_starts(&server.tracer, "worker");
    assert_eq!(
        starts.len(),
        starts_before + 1,
        "two wakes must create exactly one instance: {starts:?}"
    );
    assert_eq!(starts.last().unwrap().1, 1);
    assert_eq!(server.registry.read().await.find_by_name("worker").len(), 1);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_stop_with_idle_warden_ends_without_waiting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("idle-stop.redb")).expect("open storage"));
    let mut server = start_server(IDLE_SOURCE, storage).await;
    wait_initial_retired(&server).await;

    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    server.system_shutdown.request_stop(stop_deadline);
    let run = server.system_run.take().expect("system run handle");
    let started = std::time::Instant::now();
    wait_for("the idle system to stop", || async { run.is_finished() }).await;
    run.await.expect("system join");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "an idle serving warden must end at once when the server stops"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_during_stop_starts_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("wake-stop.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "secret")
        .expect("seed wake secret");
    let mut server = start_server(IDLE_SOURCE, storage).await;
    wait_initial_retired(&server).await;
    let starts_before = agent_starts(&server.tracer, "worker").len();

    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    server.system_shutdown.request_stop(stop_deadline);
    wait_for("the stop to seal the run", || async {
        server.system_owner.is_stopped()
    })
    .await;

    let response = server
        .post_wake("worker", "flip", "secret", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status().as_u16(), 503);
    assert_eq!(response.text().await.expect("body"), "run is stopping");
    assert_eq!(
        agent_starts(&server.tracer, "worker").len(),
        starts_before,
        "a wake during a stop must not start an instance"
    );
    assert!(server
        .registry
        .read()
        .await
        .find_by_name("worker")
        .is_empty());

    if let Some(run) = server.system_run.take() {
        wait_for("the stopped system to end", || async { run.is_finished() }).await;
        let _ = run.await;
    }
    server.stop().await;
}

#[tokio::test]
async fn forge_run_ends_when_supervised_agent_retires() {
    const SRC: &str = "\
agent worker
  on start
    retire

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on contradiction: escalate, self
  on budget: nudge, all
  on timeout: restart, self

system guarded_run
  use
    w: worker
";
    let dir: TempDir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("guarded.forge");
    std::fs::write(&program, SRC).expect("write program");
    let storage = dir.path().join("storage");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .arg("run")
        .arg(&program)
        .current_dir(dir.path())
        .env("FORGE_MOCK", "1")
        .env("FORGE_STORAGE_ROOT", &storage)
        .env("HOME", dir.path())
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_OUTPUT")
        .kill_on_drop(true);
    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn forge run");
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("forge run must end after its supervised agent retires")
        .expect("wait for forge run");
    assert!(
        output.status.success(),
        "forge run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
