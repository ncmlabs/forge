//! Issue #632: under `forge serve` the system's result consumer lives as long
//! as the server, so wakes after every agent ended are observed like initial
//! agents.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::config::ForgeConfig;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{InstanceRegistry, InstanceStatus};
use forge::runtime::server_wiring::wire_server;
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::tracer::Tracer;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, Notify};
use tokio::time::Instant;

const WAKE_BUDGET_SRC: &str = r#"#! boundary: server

use
  llm.reason

event Init
  n: Number

event Flip
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    result = reason "wake budget call"
    say result
    retire

agent starter
  on start
    emit Init(n: 1)

system serve_budget
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const WAKE_PROC_EXIT_SRC: &str = r#"#! boundary: server

event Init
  n: Number

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: wake
    emit: Beat
  subscribe Init
  on Init(n: Number)
    retire
  on Beat(n: Number)
    proc.exit(7)

agent starter
  on start
    emit Init(n: 1)

system serve_exit
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const WAKE_ORDINARY_SRC: &str = r#"#! boundary: server

event Init
  n: Number

event Flip
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    result = text.to_number("not a number")
    say result

agent starter
  on start
    emit Init(n: 1)

system serve_ordinary
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

const WAKE_CORRELATION_SRC: &str = r#"#! boundary: server

use
  llm.reason

event Init
  n: Number

event Inbound
  thread_ts: Text
  text: Text

event Flip
  thread_ts: Text
  text: Text

agent worker
  memory persistent
    thread_ts: Text
  correlate on Inbound.thread_ts
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(thread_ts: Text, text: Text)
    result = reason "correlation wake budget call"
    say result
    retire

agent starter
  on start
    emit Init(n: 1)

system serve_correlation
  use
    w: worker
    s: starter

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1", text: "hello")
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

const WAKE_HOLD_SRC: &str = r#"#! boundary: server

use
  llm.reason

event Init
  n: Number

event Flip
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    result = reason "hold wake call"
    say result
    retire

agent starter
  on start
    emit Init(n: 1)

system serve_hold
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

fn forge_command(dir: &Path, storage_root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_STORAGE_ROOT", storage_root)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_HANDLER_TIMEOUT_SECS")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY");
    cmd
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

fn write_project(dir: &Path, source: &str, budget: bool) {
    std::fs::write(dir.join("server.forge"), source).expect("write server source");
    let mut config = String::from(
        r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#,
    );
    if budget {
        config.push_str("\n[llm.budget]\nmax_cost_usd = 0.001\nalert_at_pct = 100\n");
    }
    std::fs::write(dir.join("forge.config.toml"), config).expect("write config");
}

async fn rotate_secret(dir: &Path, storage_root: &Path) -> String {
    let output = forge_command(dir, storage_root)
        .args(["wake", "rotate", "--agent", "worker", "--trigger", "flip"])
        .output()
        .await
        .expect("forge wake rotate");
    assert!(
        output.status.success(),
        "forge wake rotate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("secret utf8")
        .trim()
        .to_string()
}

struct ServeProcess {
    child: Child,
    _stdout_rx: mpsc::UnboundedReceiver<String>,
    stderr_rx: mpsc::UnboundedReceiver<String>,
    stderr_seen: String,
    port: u16,
}

fn spawn_line_reader<R>(reader: R) -> mpsc::UnboundedReceiver<String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

impl ServeProcess {
    fn start(dir: &Path, storage_root: &Path, port: u16) -> Self {
        let mut cmd = forge_command(dir, storage_root);
        cmd.args([
            "serve",
            "server.forge",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        let mut child = cmd.spawn().expect("spawn forge serve");
        let stdout = child.stdout.take().expect("server stdout");
        let stderr = child.stderr.take().expect("server stderr");
        Self {
            child,
            _stdout_rx: spawn_line_reader(stdout),
            stderr_rx: spawn_line_reader(stderr),
            stderr_seen: String::new(),
            port,
        }
    }

    async fn wait_ready(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        loop {
            if let Some(status) = self.child.try_wait().expect("poll server") {
                let seen = self.drain_stderr();
                panic!("server exited before answering HTTP: {status:?}; stderr:\n{seen}");
            }
            if client
                .get(format!("http://127.0.0.1:{}/__forge_probe", self.port))
                .send()
                .await
                .is_ok()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for server on port {}; stderr:\n{}",
                self.port,
                self.stderr_seen
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn drain_stderr(&mut self) -> String {
        while let Ok(line) = self.stderr_rx.try_recv() {
            self.stderr_seen.push_str(&line);
            self.stderr_seen.push('\n');
        }
        self.stderr_seen.clone()
    }

    async fn wait_stderr(&mut self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.stderr_rx.recv()).await {
                Ok(Some(line)) => {
                    self.stderr_seen.push_str(&line);
                    self.stderr_seen.push('\n');
                    if line.contains(needle) {
                        return line;
                    }
                }
                Ok(None) => {
                    panic!(
                        "server stderr ended before '{needle}'; seen:\n{}",
                        self.stderr_seen
                    );
                }
                Err(_) => {
                    panic!(
                        "timed out waiting for stderr '{needle}'; seen:\n{}",
                        self.stderr_seen
                    );
                }
            }
        }
    }

    async fn send_wake(
        &self,
        client: &reqwest::Client,
        secret: &str,
        path: &str,
        body: &[u8],
    ) -> reqwest::Response {
        let signature = format!("sha256={}", hmac_hex(secret, body));
        client
            .post(format!("http://127.0.0.1:{}{path}", self.port))
            .header("Content-Type", "application/json")
            .header("X-Hub-Signature-256", signature)
            .body(body.to_vec())
            .send()
            .await
            .expect("wake request")
    }

    async fn assert_health_ok(&mut self, client: &reqwest::Client) {
        let response = client
            .get(format!("http://127.0.0.1:{}/health", self.port))
            .send()
            .await
            .expect("health request");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.expect("health text"), "ok");
        self.assert_alive().await;
    }

    async fn assert_alive(&mut self) {
        assert!(
            self.child.try_wait().expect("poll server").is_none(),
            "the server must stay up; stderr:\n{}",
            self.drain_stderr()
        );
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

async fn start_idle_server(source: &str, budget: bool) -> (ServeProcess, TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage_root = dir.path().join("storage");
    write_project(dir.path(), source, budget);
    let secret = rotate_secret(dir.path(), &storage_root).await;
    let port = free_port();
    let mut server = ServeProcess::start(dir.path(), &storage_root, port);
    server.wait_ready(Duration::from_secs(15)).await;
    server
        .wait_stderr("all agents exited", Duration::from_secs(15))
        .await;
    (server, dir, secret)
}

#[tokio::test]
async fn woken_budget_error_after_last_agent_ended_stops_system() {
    let (mut server, _dir, secret) = start_idle_server(WAKE_BUDGET_SRC, true).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let response = server
        .send_wake(&client, &secret, "/wake/worker/flip", br#"{"n":1}"#)
        .await;
    assert_eq!(response.status(), 202);

    server
        .wait_stderr(
            "System runtime error: budget exceeded",
            Duration::from_secs(10),
        )
        .await;
    assert!(
        !server.stderr_seen.contains("proc.exit"),
        "budget error must not be logged as proc.exit:\n{}",
        server.stderr_seen
    );
    server.assert_alive().await;
    server.assert_health_ok(&client).await;

    let refused = server
        .send_wake(&client, &secret, "/wake/worker/flip", br#"{"n":2}"#)
        .await;
    assert_eq!(
        refused.status(),
        503,
        "a terminated lifecycle must refuse later wakes"
    );
    server.kill().await;
}

#[tokio::test]
async fn schedule_wake_after_last_agent_ended_proc_exit_ends_system() {
    let (mut server, _dir, _secret) = start_idle_server(WAKE_PROC_EXIT_SRC, false).await;
    server
        .wait_stderr("system ended with proc.exit(7)", Duration::from_secs(10))
        .await;
    assert!(
        !server.stderr_seen.contains("System runtime error"),
        "proc.exit must not be logged as a runtime error:\n{}",
        server.stderr_seen
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    server.assert_alive().await;
    server.assert_health_ok(&client).await;
    server.kill().await;
}

#[tokio::test]
async fn ordinary_woken_error_after_last_agent_ended_is_logged_and_server_goes_on() {
    let (mut server, _dir, secret) = start_idle_server(WAKE_ORDINARY_SRC, false).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");

    let first = server
        .send_wake(&client, &secret, "/wake/worker/flip", br#"{"n":1}"#)
        .await;
    assert_eq!(first.status(), 202);
    let line = server
        .wait_stderr("detached agent failed", Duration::from_secs(10))
        .await;
    assert!(
        line.contains("text.to_number"),
        "ordinary error text missing: {line}"
    );
    assert!(
        !server.stderr_seen.contains("System runtime error"),
        "an ordinary error must not stop the system:\n{}",
        server.stderr_seen
    );
    server.assert_alive().await;
    server.assert_health_ok(&client).await;

    let second = server
        .send_wake(&client, &secret, "/wake/worker/flip", br#"{"n":2}"#)
        .await;
    assert_eq!(
        second.status(),
        202,
        "the server must keep accepting wakes after an ordinary error"
    );
    server
        .wait_stderr("detached agent failed", Duration::from_secs(10))
        .await;
    server.assert_health_ok(&client).await;
    server.kill().await;
}

#[tokio::test]
async fn correlation_wake_after_last_agent_ended_is_consumed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage_root = dir.path().join("storage");
    write_project(dir.path(), WAKE_CORRELATION_SRC, true);
    std::fs::create_dir_all(&storage_root).expect("storage root");
    {
        let storage =
            forge::runtime::storage::ForgeStorage::open(&storage_root.join("server.redb"))
                .expect("open server storage");
        storage
            .upsert_correlation("worker", "thread_ts", "T1", "worker")
            .expect("seed correlation");
    }
    let port = free_port();
    let mut server = ServeProcess::start(dir.path(), &storage_root, port);
    server.wait_ready(Duration::from_secs(15)).await;
    server
        .wait_stderr("all agents exited", Duration::from_secs(15))
        .await;

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let trigger = client
        .get(format!("http://127.0.0.1:{port}/trigger"))
        .send()
        .await
        .expect("trigger request");
    assert_eq!(trigger.status(), 200);
    assert_eq!(trigger.text().await.expect("trigger text"), "ok");

    server
        .wait_stderr(
            "System runtime error: budget exceeded",
            Duration::from_secs(10),
        )
        .await;
    server.assert_alive().await;
    server.assert_health_ok(&client).await;
    server.kill().await;
}

struct GatedProvider {
    entered: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
    panics: bool,
    inner: MockProvider,
}

#[async_trait]
impl LLMProvider for GatedProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let _ = self.entered.send(req.prompt.clone());
        self.release.notified().await;
        assert!(!self.panics, "provider panics on purpose");
        self.inner.complete(req).await
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..50_000 {
        if check().await {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting for {what}");
}

async fn wait_for_timeout<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if check().await {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

const WAKE_SPAWN_CHILD_SRC: &str = r#"#! boundary: server

event Init
  n: Number

event Flip
  n: Number

event Ping
  n: Number

agent child
  subscribe Ping
  on start
    retire
  on Ping(n: Number)
    retire

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    spawn child as "c"
    retire

agent starter
  on start
    emit Init(n: 1)

system serve_spawn
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_wakes_spawning_children_leave_no_owned_ids_or_subscribers() {
    const WAKES: usize = 20;
    let program = forge::parser::parse(WAKE_SPAWN_CHILD_SRC).expect("parse source");
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "test-secret")
        .expect("seed wake secret");
    let config = ForgeConfig::default_mock_config();
    let providers =
        Arc::new(ProviderRegistry::from_config(config.clone()).expect("mock provider registry"));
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
    let mut wired = wire_server(
        executor,
        &config,
        event_bus.clone(),
        events_tx,
        instance_registry.clone(),
        warden_snapshots,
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
    let system_shutdown = wired.stop.system.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let port = listener.local_addr().expect("listener addr").port();
    let system_run = wired.system_run.take();
    let router = wired.server.build_router();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    wait_for_timeout("initial agents to run and retire", || async {
        let log = tracer.captured_log();
        let worker_retired = log.iter().any(|(name, value)| {
            name == "AgentShutdown" && value["agent"] == "worker" && value["reason"] == "retire"
        });
        let starter_ended = log
            .iter()
            .any(|(name, value)| name == "AgentShutdown" && value["agent"] == "starter");
        worker_retired && starter_ended
    })
    .await;
    wait_for_timeout("initial agents to be consumed", || async {
        let mut reg = instance_registry.write().await;
        reg.find_by_name("worker").is_empty()
            && reg.find_by_name("starter").is_empty()
            && reg.detached_running(Some(&system_owner)) == 0
            && !reg.has_finished_detached(Some(&system_owner))
            && system_owner.owned_instances().is_empty()
    })
    .await;
    let baseline_subscribers = event_bus.read().await.subscription_info().len();

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    for i in 0..WAKES {
        let body = format!(r#"{{"n":{i}}}"#);
        let signature = format!("sha256={}", hmac_hex("test-secret", body.as_bytes()));
        let response = client
            .post(format!("http://127.0.0.1:{port}/wake/worker/flip"))
            .header("Content-Type", "application/json")
            .header("X-Hub-Signature-256", signature)
            .body(body.into_bytes())
            .send()
            .await
            .expect("wake request");
        let status = response.status();
        let text = response.text().await.expect("wake response body");
        assert_eq!(status, 202, "wake {i} must be accepted: {text}");
        wait_for_timeout("woken agent and its child to end", || async {
            let reg = instance_registry.read().await;
            reg.find_by_name("worker").is_empty()
                && reg.find_by_name("child").len() == i + 1
                && system_owner.owned_instances().is_empty()
        })
        .await;
    }

    wait_for_timeout("ended children", || async {
        let reg = instance_registry.read().await;
        let children = reg.find_by_name("child");
        children.len() == WAKES
            && children
                .iter()
                .all(|info| info.status == InstanceStatus::Ended)
    })
    .await;
    wait_for_timeout("owned ids and detached handles to drain", || async {
        let mut reg = instance_registry.write().await;
        reg.detached_running(Some(&system_owner)) == 0
            && !reg.has_finished_detached(Some(&system_owner))
            && system_owner.owned_instances().is_empty()
    })
    .await;

    assert!(
        system_owner.owned_instances().is_empty(),
        "woken agents and their children must not leave owned ids behind"
    );
    let subscribers = event_bus.read().await.subscription_info().len();
    assert!(
        subscribers <= baseline_subscribers,
        "woken agents and their children must not leave bus subscribers behind: \
         baseline={baseline_subscribers}, after={subscribers}"
    );
    assert!(
        system_run
            .as_ref()
            .is_some_and(|handle| !handle.is_finished()),
        "serve system monitor must still run after {WAKES} wake cycles"
    );

    server_task.abort();
    if let Some(shutdown) = system_shutdown {
        shutdown.request_stop(tokio::time::Instant::now() + Duration::from_secs(1));
    }
    if let Some(handle) = system_run {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
}

#[tokio::test(start_paused = true)]
async fn wake_after_last_agent_ended_is_tracked_and_consumed_until_server_stops() {
    let program = forge::parser::parse(WAKE_HOLD_SRC).expect("parse source");
    let dir = tempfile::tempdir().expect("tempdir");
    let storage =
        Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("open storage"));
    storage
        .upsert_wake_secret("worker", "flip", "test-secret")
        .expect("seed wake secret");
    let config = ForgeConfig::default_mock_config();
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(GatedProvider {
            entered: entered_tx,
            release: release.clone(),
            panics: false,
            inner: MockProvider::new("mock"),
        }),
    );
    let tracer = Tracer::with_capture();
    let (events_tx, _) = broadcast::channel(256);
    let event_bus =
        EventBus::new_shared_with_capacity(Some(tracer.clone()), config.inbox_capacity());
    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let warden_snapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let executor = TaskExecutor::new(program, Arc::new(providers), Some(tracer.clone()))
        .with_config(config.clone())
        .with_storage(storage.clone())
        .with_stdout_echo(false);
    let mut wired = wire_server(
        executor,
        &config,
        event_bus,
        events_tx,
        instance_registry.clone(),
        warden_snapshots,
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let port = listener.local_addr().expect("listener addr").port();
    let system_run = wired.system_run.take();
    let router = wired.server.build_router();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    wait_for("initial agents to unregister", || async {
        let reg = instance_registry.read().await;
        reg.find_by_name("worker").is_empty() && reg.find_by_name("starter").is_empty()
    })
    .await;
    for _ in 0..3 {
        tokio::time::advance(Duration::from_millis(60)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        system_run
            .as_ref()
            .is_some_and(|handle| !handle.is_finished()),
        "serve system monitor ended when its first agents ended"
    );

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let body = br#"{"n":1}"#;
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let response = client
        .post(format!("http://127.0.0.1:{port}/wake/worker/flip"))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("wake request");
    assert_eq!(response.status(), 202);

    loop {
        if let Ok(prompt) = entered_rx.try_recv() {
            assert!(prompt.contains("hold wake call"), "prompt: {prompt}");
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        instance_registry
            .write()
            .await
            .detached_running(Some(&system_owner)),
        1,
        "the serve monitor must keep the woken agent's handle"
    );

    release.notify_one();
    wait_for("woken agent to say its result", || async {
        tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "say" && value["text"] == "mock response")
    })
    .await;
    tokio::time::advance(Duration::from_millis(60)).await;
    wait_for("serve monitor to consume the woken result", || async {
        let mut reg = instance_registry.write().await;
        reg.detached_running(Some(&system_owner)) == 0
            && !reg.has_finished_detached(Some(&system_owner))
            && reg.find_by_name("worker").is_empty()
    })
    .await;
    assert!(
        system_run
            .as_ref()
            .is_some_and(|handle| !handle.is_finished()),
        "serve system monitor must still run after consuming the wake"
    );

    server_task.abort();
}

/// An agent that panics while the bus is in use leaves no subscription: the
/// monitor cannot take the bus at once and hands the removal to a cleanup task.
#[tokio::test(start_paused = true)]
async fn panicked_agent_is_unsubscribed_when_the_bus_was_busy() {
    let source = "use\n  llm.reason\n\nevent Flip\n  n: Number\n\nagent worker\n  subscribe Flip\n  on start\n    x = reason \"hi\"\n    say x\n  on Flip(n: Number)\n    retire\n\nsystem s\n  use\n    w: worker\n";
    let program = forge::parser::parse(source).expect("parse source");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            forge::ast::TopLevel::System(system) => Some(system.clone()),
            _ => None,
        })
        .expect("system declaration");
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(GatedProvider {
            entered: entered_tx,
            release: release.clone(),
            panics: true,
            inner: MockProvider::new("mock"),
        }),
    );
    let runtime = SystemRuntime::new(&decl, &program, Arc::new(providers), None, None)
        .expect("system builds")
        .with_serve_lifetime();
    let bus = runtime.event_bus().clone();
    let owner = runtime.run_owner().clone();
    let system = tokio::spawn(async move { runtime.start().await });
    tokio::time::timeout(Duration::from_secs(10), entered_rx.recv())
        .await
        .expect("the agent must ask the model")
        .expect("provider alive");

    let busy = bus.read().await;
    assert_eq!(busy.subscription_info().len(), 1);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !owner.owned_instances().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the monitor must see the panicked agent while the bus is busy");
    assert_eq!(busy.subscription_info().len(), 1);
    drop(busy);

    tokio::time::timeout(Duration::from_secs(10), async {
        while !bus.read().await.subscription_info().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the subscription of the panicked agent must be removed");
    system.abort();
}
