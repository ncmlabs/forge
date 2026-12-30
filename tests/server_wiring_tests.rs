// Shared server/system wiring tests (#789): the library function both
// `forge serve` and generated server binaries call must install the
// correlation and webhook drivers.

use std::sync::Arc;

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::http_server::ForgeServer;
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::server_wiring::wire_server;
use forge::runtime::storage::ForgeStorage;
use forge::tracer::Tracer;
use tokio::sync::broadcast;

const CORRELATE_SRC: &str = r#"#! boundary: server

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

system wired_correlate
  use
    w: worker

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1", text: "hello")
  give "ok"
"#;

const WEBHOOK_SRC: &str = r#"#! boundary: server

event Pinged
  value: Text

agent hooker
  webhook ping
    mode: wake
    emit: Pinged
  on Pinged(value: Text)
    say "webhook:{value}"

system wired_webhook
  use
    h: hooker

endpoint health() -> Text
  give "ok"
"#;

struct SpawnedServer {
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SpawnedServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_server(server: ForgeServer) -> SpawnedServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let port = listener.local_addr().expect("listener addr").port();
    let router = server.build_router();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    SpawnedServer {
        base: format!("http://127.0.0.1:{port}"),
        task,
    }
}

async fn wire_test_server(
    source: &str,
    seed: impl FnOnce(&ForgeStorage),
) -> (SpawnedServer, Tracer, tempfile::TempDir) {
    let program = forge::parser::parse(source).expect("parse test program");
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("open test storage"));
    seed(&storage);

    let config = ForgeConfig::default_mock_config();
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock providers"));
    let tracer = Tracer::with_capture();
    let (events_tx, _) = broadcast::channel(256);
    let event_bus =
        EventBus::new_shared_with_capacity(Some(tracer.clone()), config.inbox_capacity());
    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let warden_snapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));

    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_config(config.clone())
        .with_storage(storage.clone())
        .with_stdout_echo(false);
    let wired = wire_server(
        executor,
        &config,
        event_bus,
        events_tx,
        instance_registry,
        warden_snapshots,
        Some(storage.clone()),
        Some(storage.clone()),
        None,
        None,
    )
    .await;

    (spawn_server(wired.server).await, tracer, dir)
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

async fn wait_for_say(tracer: &Tracer, expected: &str) {
    for _ in 0..20_000 {
        if say_texts(tracer).iter().any(|text| text == expected) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!(
        "expected say '{expected}', got {:?}; log: {:?}",
        say_texts(tracer),
        tracer.captured_log()
    );
}

async fn wait_for_started(tracer: &Tracer, agent: &str) {
    for _ in 0..20_000 {
        if tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "AgentStarted" && value["agent"] == agent)
        {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!(
        "agent '{agent}' did not start; log: {:?}",
        tracer.captured_log()
    );
}

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[tokio::test]
async fn shared_wiring_routes_correlated_event_to_agent() {
    let (server, tracer, _dir) = wire_test_server(CORRELATE_SRC, |storage| {
        storage
            .upsert_correlation("worker", "thread_ts", "T1", "worker")
            .expect("seed correlation row");
    })
    .await;
    wait_for_started(&tracer, "worker").await;

    let response = reqwest::get(format!("{}/trigger", server.base))
        .await
        .expect("trigger request");
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");

    wait_for_say(&tracer, "reply:T1:hello").await;
}

#[tokio::test]
async fn shared_wiring_routes_signed_webhook_to_agent() {
    let (server, tracer, _dir) = wire_test_server(WEBHOOK_SRC, |storage| {
        storage
            .upsert_wake_secret("hooker", "ping", "test-secret")
            .expect("seed wake secret");
    })
    .await;
    wait_for_started(&tracer, "hooker").await;

    let body = br#"{"value":"hello"}"#;
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let response = reqwest::Client::new()
        .post(format!("{}/wake/hooker/ping", server.base))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook request");
    assert_eq!(response.status(), 202);

    wait_for_say(&tracer, "webhook:hello").await;
}
