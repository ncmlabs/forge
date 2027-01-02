// Issue #607 — an event that does not fit an inbox is a terminal error.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use forge::runtime::event_bus::{EventBus, EventPayload};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-inbox-overflow-{}-{}-{n}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, content: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MOCK_CONFIG: &str = r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"
"#;

fn config_with_capacity(capacity: &str) -> String {
    format!(
        r#"{MOCK_CONFIG}
[system]
inbox_capacity = {capacity}
"#
    )
}

fn forge_command(config: &Path, args: &[&str], trace: bool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args)
        .env("FORGE_CONFIG", config)
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_TRACE");
    if trace {
        cmd.env("FORGE_TRACE", "1");
    }
    cmd
}

fn forge(config: &Path, args: &[&str], trace: bool) -> Output {
    forge_command(config, args, trace)
        .output()
        .expect("failed to execute forge")
}

fn self_publisher_source(emits: usize, retire: bool) -> String {
    let mut source =
        String::from("event Item\n  n: Number\n\nagent keeper\n  subscribe Item\n  on start\n");
    for n in 1..=emits {
        source.push_str(&format!("    emit Item(n: {n})\n"));
    }
    if retire {
        source.push_str("    retire\n");
    }
    source.push_str(&format!(
        "  on Item(n: Number)\n    say \"{{n}}\"\n    if n == {emits}\n      retire\n\n\
         system one\n  use\n    keeper: keeper\n"
    ));
    source
}

fn source_with_warden(emits: usize) -> String {
    let mut source = self_publisher_source(emits, false);
    source.push_str("\nwarden boss\n  manages [keeper]\n  on crash: restart, self\n");
    source
}

fn json(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"))
}

fn assert_exit(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "exit code mismatch; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn prefilled_full_subscriber(
    bus: &forge::runtime::event_bus::SharedEventBus,
    event: &str,
) -> (
    tokio::sync::mpsc::Sender<EventPayload>,
    tokio::sync::mpsc::Receiver<EventPayload>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into(event, "full", None, tx.clone());
    tx.try_send(EventPayload {
        event_name: event.to_string(),
        args: Vec::new(),
        source_agent: "prefill".to_string(),
        fields: std::collections::HashMap::new(),
    })
    .expect("prefill full subscriber");
    (tx, rx)
}

#[test]
fn self_publisher_at_capacity_delivers_every_event_once_in_order() {
    let dir = TempDir::new("capacity-64");
    let config = dir.file("forge.config.toml", MOCK_CONFIG);
    let program = dir.file("program.forge", &self_publisher_source(64, false));

    let output = forge(
        &config,
        &["run", "--json", program.to_str().unwrap()],
        false,
    );
    assert_exit(&output, 0);
    let doc = json(&output);
    let expected: Vec<serde_json::Value> = (1..=64)
        .map(|n| serde_json::Value::String(n.to_string()))
        .collect();
    assert_eq!(doc["data"]["output"], serde_json::Value::Array(expected));
    assert!(doc["error"].is_null());
}

#[test]
fn self_publisher_over_capacity_fails_in_text_and_json_with_tracing_off() {
    let dir = TempDir::new("overflow-65");
    let config = dir.file("forge.config.toml", MOCK_CONFIG);
    let program = dir.file("program.forge", &self_publisher_source(65, false));

    let text = forge(&config, &["run", program.to_str().unwrap()], false);
    assert_exit(&text, 1);
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert!(stderr.contains("InboxOverflow"), "{stderr}");
    assert!(stderr.contains("Item"), "{stderr}");
    assert!(stderr.contains("keeper"), "{stderr}");

    let json_out = forge(
        &config,
        &["run", "--json", program.to_str().unwrap()],
        false,
    );
    assert_exit(&json_out, 1);
    let doc = json(&json_out);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "runtime");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("InboxOverflow"), "{message}");
    assert!(message.contains("Item"), "{message}");
    assert!(message.contains("keeper"), "{message}");
}

#[test]
fn configured_capacity_two_passes_two_and_fails_three_and_zero_is_refused() {
    let dir = TempDir::new("capacity-2");
    let config = dir.file("forge.config.toml", &config_with_capacity("2"));
    let two = dir.file("two.forge", &self_publisher_source(2, false));
    let three = dir.file("three.forge", &self_publisher_source(3, false));

    let ok = forge(&config, &["run", "--json", two.to_str().unwrap()], false);
    assert_exit(&ok, 0);
    assert_eq!(json(&ok)["data"]["output"], serde_json::json!(["1", "2"]));

    let failed = forge(&config, &["run", three.to_str().unwrap()], false);
    assert_exit(&failed, 1);
    assert!(String::from_utf8_lossy(&failed.stderr).contains("InboxOverflow"));

    let zero_config = dir.file("zero.config.toml", &config_with_capacity("0"));
    let refused = forge(&zero_config, &["run", two.to_str().unwrap()], false);
    assert_exit(&refused, 1);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("inbox_capacity"), "{stderr}");
}

#[test]
fn huge_inbox_capacity_is_refused_before_channel_allocation() {
    let dir = TempDir::new("huge-capacity");
    let config = dir.file(
        "forge.config.toml",
        &config_with_capacity("9223372036854775807"),
    );
    let program = dir.file("program.forge", &self_publisher_source(1, true));
    let output = forge(&config, &["run", program.to_str().unwrap()], false);
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("inbox_capacity"), "{stderr}");
    assert!(!stderr.contains("panic"), "{stderr}");
}

#[test]
fn forge_run_full_and_healthy_agent_reports_partial_delivery() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = TempDir::new("full-and-healthy");
    let config = dir.file("forge.config.toml", &config_with_capacity("1"));
    let source = r#"event Item
  n: Number

agent filler
  on start
    emit Item(n: 1)
    retire

agent full
  subscribe Item
  on start
    command ["sleep", "30"]

agent healthy
  subscribe Item
  on Item(n: Number)
    if n == 1
      say "healthy"
      emit Item(n: 2)

system one
  use
    f: filler
    full: full
    h: healthy
"#;
    let program = dir.file("program.forge", source);
    let started = Instant::now();
    let mut child = forge_command(&config, &["run", program.to_str().unwrap()], false)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute forge");
    let stdout_pipe = child.stdout.take().expect("forge stdout pipe");
    let stderr_pipe = child.stderr.take().expect("forge stderr pipe");
    let stdout_reader = std::thread::spawn(move || {
        let mut pipe = stdout_pipe;
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).expect("read forge stdout");
        bytes
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut pipe = stderr_pipe;
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).expect("read forge stderr");
        bytes
    });
    let status = child.wait().expect("wait for forge");
    let forge_exit = started.elapsed();
    let stdout = stdout_reader.join().expect("stdout reader");
    let stderr = stderr_reader.join().expect("stderr reader");
    let pipes_closed = started.elapsed();
    let output = Output {
        status,
        stdout,
        stderr,
    };
    assert!(
        forge_exit < Duration::from_secs(20),
        "forge must exit before the 30 s handler ends: forge exit {forge_exit:?}, pipes closed {pipes_closed:?}"
    );
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("inbox capacity 1 exceeded"),
        "configured capacity missing: {stderr}"
    );
    assert!(
        stderr.contains("1 received the event, 1 did not receive the event"),
        "partial-delivery counts missing: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches("healthy").count(),
        1,
        "healthy agent must print its copy once: {stdout:?}"
    );
}

#[tokio::test]
async fn configured_capacity_applies_after_warden_restart() {
    use std::process::Stdio;
    use std::time::Duration;

    let dir = TempDir::new("restart-capacity");
    let config = dir.file("forge.config.toml", &config_with_capacity("1"));
    let source = r#"event Kick
  n: Number

event Burst
  n: Number

agent driver
  on start
    emit Kick(n: 1)
    retire

agent worker
  subscribe Kick
  subscribe Burst
  on start
    exec "sleep 1"
  on Kick(n: Number)
    say 1 / 0
  on Burst(n: Number)
    say "burst {n}"
    if n == 2
      retire

agent coordinator
  subscribe WardenRestarted
  on WardenRestarted(agent_name: Text, cause: Text, attempt: Number)
    if agent_name == "worker"
      emit Burst(n: 1)
      emit Burst(n: 2)
      retire

warden boss
  manages [worker]
  on crash: restart, self

system one
  use
    d: driver
    w: worker
    c: coordinator
"#;
    let program = dir.file("program.forge", source);
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(["run", program.to_str().unwrap()])
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_TRACE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .expect("forge run did not finish")
        .expect("spawn forge run");
    assert_eq!(
        output.status.code(),
        Some(1),
        "exit code mismatch; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("InboxOverflow"),
        "restart lost configured capacity: {stderr}"
    );
    assert!(
        stderr.contains("inbox capacity 1 exceeded"),
        "restart used the wrong capacity: {stderr}"
    );
}

#[tokio::test]
async fn configured_capacity_applies_under_forge_serve() {
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, BufReader};

    let dir = TempDir::new("serve-capacity");
    let config = dir.file("forge.config.toml", &config_with_capacity("1"));
    let source = r#"event Item
  n: Number

agent keeper
  subscribe Item
  on start
    emit Item(n: 1)
    emit Item(n: 2)
    retire

system one
  use
    keeper: keeper
"#;
    let program = dir.file("program.forge", source);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args([
            "serve",
            program.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_TRACE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn forge serve");
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(10)).await;
    let stderr = child.stderr.take().expect("serve stderr");
    let mut lines = BufReader::new(stderr).lines();
    let report = tokio::time::timeout(Duration::from_secs(10), async {
        let mut seen = String::new();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if seen.contains("InboxOverflow") {
                        return seen;
                    }
                }
                _ => return seen,
            }
        }
    })
    .await
    .expect("forge serve did not report the overflow");
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert!(
        report.contains("InboxOverflow"),
        "serve log missing overflow: {report}"
    );
    assert!(
        report.contains("inbox capacity 1 exceeded"),
        "serve ignored configured capacity: {report}"
    );
}

struct FlowGateProvider {
    name: String,
    caps: forge::llm::ProviderCapabilities,
    started: tokio::sync::mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<std::collections::HashMap<String, std::sync::mpsc::Receiver<()>>>,
}

#[async_trait::async_trait]
impl forge::llm::LLMProvider for FlowGateProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &forge::llm::ProviderCapabilities {
        &self.caps
    }

    async fn complete(
        &self,
        req: forge::llm::CompletionRequest,
    ) -> Result<forge::llm::CompletionResponse, forge::llm::ProviderError> {
        let label = ["overflow", "budget", "block", "slow"]
            .iter()
            .find(|label| req.prompt.contains(**label))
            .copied()
            .unwrap_or("plain");
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        release.recv().expect("the test releases both stages");
        match label {
            "overflow" | "block" | "slow" => Ok(forge::llm::CompletionResponse {
                content: "overflow answer".to_string(),
                tool_calls: Vec::new(),
                tokens_in: 1,
                tokens_out: 1,
                latency_ms: 1,
                model_used: "mock-model".to_string(),
                provider_name: self.name.clone(),
                cost_usd: 0.0,
                confidence: forge::llm::AnswerConfidence::measured(0.85),
            }),
            "budget" => Err(forge::llm::ProviderError::Budget(
                forge::llm::cost_tracker::BudgetError::Exceeded {
                    spent: 0.01,
                    budget: 0.0,
                },
            )),
            _ => Err(forge::llm::ProviderError::Rejected {
                provider: self.name.clone(),
                reason: "plain failed".to_string(),
            }),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_budget_stage_with_sibling_overflow_fails_fn_main_and_endpoint() {
    use forge::runtime::executor::{RuntimeError, TaskExecutor};
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::task_owner::RunOwner;

    let body = r#"use
  llm.reason

event Item
  n: Number

flow competing
  gives Text

  stage budget_stage
    result = reason "budget probe"
    give result

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result
"#;
    for endpoint in [false, true] {
        let source = if endpoint {
            format!(
                "#! boundary: server\n\n{body}\nendpoint wait() -> Text\n  result = competing()\n  give result\n"
            )
        } else {
            format!("{body}\nfn main\n  result = competing()\n  say result\n")
        };
        let program = forge::parser::parse(&source).expect("parse");
        let (providers, mut started, senders) = flow_gate_provider_with(&["overflow", "budget"]);
        let bus = EventBus::new_shared(None);
        let _full = prefilled_full_subscriber(&bus, "Item").await;
        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, providers, None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone())
            .with_stdout_echo(false);

        if endpoint {
            let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server_handle = tokio::spawn(async move {
                let _ = axum::serve(listener, server.build_router()).await;
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

            let client = reqwest::Client::new();
            let request = client.get(format!("http://127.0.0.1:{port}/wait")).send();
            let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(
                    request,
                    release_flow_in_order("overflow", "budget", &mut started, &senders, &owner, 1,)
                )
            })
            .await
            .expect("the endpoint must answer");
            let response = response.expect("endpoint request");
            assert_eq!(response.status().as_u16(), 503);
            let body = response.text().await.unwrap();
            assert!(body.contains("InboxOverflow"), "{body}");
            server_handle.abort();
        } else {
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (result, ()) = tokio::join!(
                    executor.run(),
                    release_flow_in_order("overflow", "budget", &mut started, &senders, &owner, 0,)
                );
                result
            })
            .await
            .expect("the flow must end");
            assert!(
                matches!(outcome, Err(RuntimeError::InboxOverflow { .. })),
                "fn main returned {outcome:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endpoint_try_or_returns_latched_overflow_without_evaluating_fallback() {
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::task_owner::RunOwner;

    let source = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow competing
  gives Text

  stage ordinary
    result = reason "plain probe"
    give result

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result

flow fallback_wait
  gives Text

  stage waiting
    result = reason "slow probe"
    give result

endpoint wait() -> Text
  result = try competing() or fallback_wait()
  give result
"#;
    let program = forge::parser::parse(source).expect("parse");
    let (providers, mut started, senders) = flow_gate_provider_with(&["overflow", "plain", "slow"]);
    let bus = EventBus::new_shared(None);
    let _full = prefilled_full_subscriber(&bus, "Item").await;
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, None)
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

    let client = reqwest::Client::new();
    let request = client.get(format!("http://127.0.0.1:{port}/wait")).send();
    let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            request,
            release_flow_in_order("overflow", "plain", &mut started, &senders, &owner, 1,)
        )
    })
    .await
    .expect("the endpoint must not evaluate the gated fallback");
    let response = response.expect("endpoint request");
    assert_eq!(response.status().as_u16(), 503);
    let body = response.text().await.unwrap();
    assert!(body.contains("InboxOverflow"), "{body}");
    server_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_flow_cancelled_overflow_inside_try_or_fails_fn_main_and_endpoint() {
    use forge::runtime::executor::{RuntimeError, TaskExecutor};
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::task_owner::RunOwner;

    let body = r#"use
  llm.reason

event Item
  n: Number

flow inner
  gives Text

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result

  stage blocked
    result = reason "block probe"
    give result

flow outer
  gives Text

  stage plain
    give reason "plain probe"

  stage call_inner
    give inner()
"#;
    for endpoint in [false, true] {
        let source = if endpoint {
            format!(
                "#! boundary: server\n\n{body}\nendpoint wait() -> Text\n  result = try outer() or \"fallback\"\n  give result\n"
            )
        } else {
            format!("{body}\nfn main\n  result = try outer() or \"fallback\"\n  say result\n")
        };
        let program = forge::parser::parse(&source).expect("parse");
        let (providers, mut started, senders) =
            flow_gate_provider_with(&["overflow", "plain", "block"]);
        let bus = EventBus::new_shared(None);
        let _full = prefilled_full_subscriber(&bus, "Item").await;
        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, providers, None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone())
            .with_stdout_echo(false);

        let orchestrate = async {
            let mut seen = std::collections::HashSet::new();
            while seen.len() < 3 {
                let label = started
                    .recv()
                    .await
                    .expect("every stage must reach its provider");
                seen.insert(label);
            }
            assert!(
                seen.contains("overflow") && seen.contains("plain") && seen.contains("block"),
                "unexpected stages: {seen:?}"
            );
            let extra = usize::from(endpoint);
            assert_eq!(
                owner.running(),
                4 + extra,
                "two outer stages and two inner stages must be running"
            );
            senders["overflow"]
                .send(())
                .expect("release overflow stage");
            // The overflowing stage task ends only after its emit returned the
            // InboxOverflow and latched it; the inner flow then aborts its
            // blocked sibling, leaving the two outer stages.
            while owner.running() > 2 + extra {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                owner.running(),
                2 + extra,
                "the inner stages must have ended"
            );
            senders["plain"].send(()).expect("release plain stage");
        };

        if endpoint {
            let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server_handle = tokio::spawn(async move {
                let _ = axum::serve(listener, server.build_router()).await;
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

            let client = reqwest::Client::new();
            let request = client.get(format!("http://127.0.0.1:{port}/wait")).send();
            let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(request, orchestrate)
            })
            .await
            .expect("the endpoint must answer");
            let response = response.expect("endpoint request");
            assert_eq!(response.status().as_u16(), 503);
            let body = response.text().await.unwrap();
            assert!(body.contains("InboxOverflow"), "{body}");
            server_handle.abort();
        } else {
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (result, ()) = tokio::join!(executor.run(), orchestrate);
                result
            })
            .await
            .expect("the flow must end");
            assert!(
                matches!(outcome, Err(RuntimeError::InboxOverflow { .. })),
                "fn main returned {outcome:?}"
            );
        }
        senders["block"].send(()).expect("release blocked stage");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while owner.running() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the blocked stage must end after release");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_endpoint_requests_have_independent_overflow_latches() {
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::task_owner::RunOwner;

    let source = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

endpoint overflow_probe() -> Text
  emit Item(n: 1)
  give "ok"

endpoint slow_probe() -> Text
  result = reason "slow probe"
  give "ok"
"#;
    let program = forge::parser::parse(source).expect("parse");
    let (providers, mut started, releases) = async_gate_provider(&["slow"]);
    let bus = EventBus::new_shared(None);
    let _full = prefilled_full_subscriber(&bus, "Item").await;
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, None)
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

    let client = reqwest::Client::new();
    let slow_client = client.clone();
    let slow_base = base.clone();
    let slow = tokio::spawn(async move {
        slow_client
            .get(format!("{slow_base}/slow_probe"))
            .send()
            .await
            .expect("slow request")
    });
    let label = tokio::time::timeout(std::time::Duration::from_secs(2), started.recv())
        .await
        .expect("the slow request must reach its provider")
        .expect("provider started channel");
    assert_eq!(label, "slow");

    let fast = client
        .get(format!("{base}/overflow_probe"))
        .send()
        .await
        .expect("overflowing request");
    assert_eq!(fast.status().as_u16(), 503);
    assert!(fast.text().await.unwrap().contains("InboxOverflow"));

    releases["slow"].notify_one();
    let slow = tokio::time::timeout(std::time::Duration::from_secs(2), slow)
        .await
        .expect("the slow request must finish")
        .expect("slow request task");
    assert_eq!(slow.status().as_u16(), 200);
    assert_eq!(slow.text().await.unwrap(), "ok");
    server_handle.abort();
}

fn flow_gate_provider() -> (
    std::sync::Arc<forge::llm::registry::ProviderRegistry>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    std::collections::HashMap<String, std::sync::mpsc::Sender<()>>,
) {
    flow_gate_provider_with(&["plain", "overflow"])
}

fn flow_gate_provider_with(
    labels: &[&str],
) -> (
    std::sync::Arc<forge::llm::registry::ProviderRegistry>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    std::collections::HashMap<String, std::sync::mpsc::Sender<()>>,
) {
    let mut releases = std::collections::HashMap::new();
    let mut senders = std::collections::HashMap::new();
    for label in labels {
        let (tx, rx) = std::sync::mpsc::channel();
        senders.insert((*label).to_string(), tx);
        releases.insert((*label).to_string(), rx);
    }
    let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut registry = forge::llm::registry::ProviderRegistry::new("mock");
    registry.register(
        "mock",
        std::sync::Arc::new(FlowGateProvider {
            name: "mock".to_string(),
            caps: forge::llm::ProviderCapabilities::default(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    (std::sync::Arc::new(registry), started_rx, senders)
}

async fn release_flow_in_order(
    first: &str,
    second: &str,
    started: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    senders: &std::collections::HashMap<String, std::sync::mpsc::Sender<()>>,
    owner: &forge::runtime::task_owner::RunOwner,
    extra: usize,
) {
    let mut seen = std::collections::HashSet::new();
    while seen.len() < 2 {
        let label = started
            .recv()
            .await
            .expect("both stages must reach their provider");
        seen.insert(label);
    }
    assert_eq!(
        owner.running(),
        2 + extra,
        "both stages must be owner tasks"
    );
    senders[first].send(()).expect("release first stage");
    while owner.running() != 1 + extra {
        tokio::task::yield_now().await;
    }
    senders[second].send(()).expect("release second stage");
}

struct AsyncGateProvider {
    name: String,
    caps: forge::llm::ProviderCapabilities,
    started: tokio::sync::mpsc::UnboundedSender<String>,
    releases:
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Notify>>>,
}

#[async_trait::async_trait]
impl forge::llm::LLMProvider for AsyncGateProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &forge::llm::ProviderCapabilities {
        &self.caps
    }

    async fn complete(
        &self,
        req: forge::llm::CompletionRequest,
    ) -> Result<forge::llm::CompletionResponse, forge::llm::ProviderError> {
        let label = ["overflow", "budget", "slow", "wait"]
            .iter()
            .find(|label| req.prompt.contains(**label))
            .copied()
            .unwrap_or("plain");
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(label)
            .expect("one release per label")
            .clone();
        release.notified().await;
        match label {
            "overflow" | "slow" | "wait" => Ok(forge::llm::CompletionResponse {
                content: format!("{label} answer"),
                tool_calls: Vec::new(),
                tokens_in: 1,
                tokens_out: 1,
                latency_ms: 1,
                model_used: "mock-model".to_string(),
                provider_name: self.name.clone(),
                cost_usd: 0.0,
                confidence: forge::llm::AnswerConfidence::measured(0.85),
            }),
            "budget" => Err(forge::llm::ProviderError::Budget(
                forge::llm::cost_tracker::BudgetError::Exceeded {
                    spent: 0.01,
                    budget: 0.0,
                },
            )),
            _ => Err(forge::llm::ProviderError::Rejected {
                provider: self.name.clone(),
                reason: "plain failed".to_string(),
            }),
        }
    }
}

fn async_gate_provider(
    labels: &[&str],
) -> (
    std::sync::Arc<forge::llm::registry::ProviderRegistry>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    std::collections::HashMap<String, std::sync::Arc<tokio::sync::Notify>>,
) {
    let mut releases = std::collections::HashMap::new();
    for label in labels {
        releases.insert(
            (*label).to_string(),
            std::sync::Arc::new(tokio::sync::Notify::new()),
        );
    }
    let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut registry = forge::llm::registry::ProviderRegistry::new("mock");
    registry.register(
        "mock",
        std::sync::Arc::new(AsyncGateProvider {
            name: "mock".to_string(),
            caps: forge::llm::ProviderCapabilities::default(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases.clone()),
        }),
    );
    (std::sync::Arc::new(registry), started_rx, releases)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_overflow_wins_over_ordinary_stage_error_in_both_orders() {
    use forge::runtime::executor::{RuntimeError, TaskExecutor};
    use forge::runtime::task_owner::RunOwner;

    for (first, second) in [("plain", "overflow"), ("overflow", "plain")] {
        let program = forge::parser::parse(
            r#"use
  llm.reason

event Item
  n: Number

flow competing
  gives Text

  stage plain
    result = reason "plain probe"
    give result

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result

fn main
  result = try competing() or "fallback"
  say result
"#,
        )
        .expect("parse");
        let (providers, mut started, senders) = flow_gate_provider();
        let bus = EventBus::new_shared(None);
        let (full_tx, _keep_full) = tokio::sync::mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Item", "full", None, full_tx.clone());
        full_tx
            .try_send(EventPayload {
                event_name: "Item".to_string(),
                args: Vec::new(),
                source_agent: "prefill".to_string(),
                fields: std::collections::HashMap::new(),
            })
            .expect("prefill full subscriber");
        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, providers, None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone())
            .with_stdout_echo(false);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(
                executor.run(),
                release_flow_in_order(first, second, &mut started, &senders, &owner, 0)
            );
            result
        })
        .await
        .expect("the flow must end");
        assert!(
            matches!(outcome, Err(RuntimeError::InboxOverflow { .. })),
            "{first}-then-{second}: overflow must win, got {outcome:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_overflow_passes_through_task_if_fails_without_running_block() {
    use forge::runtime::executor::{RuntimeError, TaskExecutor};
    use forge::runtime::task_owner::RunOwner;

    for (first, second) in [("plain", "overflow"), ("overflow", "plain")] {
        let program = forge::parser::parse(
            r#"use
  llm.reason

event Item
  n: Number

flow competing
  gives Text

  stage plain
    result = reason "plain probe"
    give result

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result

task guarded
  gives Text
  do
    result = competing()
    give result
  if fails
    say "BAD-BLOCK"
    give "fallback"

fn main
  say guarded()
"#,
        )
        .expect("parse");
        let (providers, mut started, senders) = flow_gate_provider();
        let bus = EventBus::new_shared(None);
        let (full_tx, _keep_full) = tokio::sync::mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Item", "full", None, full_tx.clone());
        full_tx
            .try_send(EventPayload {
                event_name: "Item".to_string(),
                args: Vec::new(),
                source_agent: "prefill".to_string(),
                fields: std::collections::HashMap::new(),
            })
            .expect("prefill full subscriber");
        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, providers, None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone())
            .with_stdout_echo(false);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(
                executor.run(),
                release_flow_in_order(first, second, &mut started, &senders, &owner, 0)
            );
            result
        })
        .await
        .expect("the flow must end");
        assert!(
            matches!(outcome, Err(RuntimeError::InboxOverflow { .. })),
            "{first}-then-{second}: overflow must pass through if fails, got {outcome:?}"
        );
        assert!(
            executor.outputs().is_empty(),
            "{first}-then-{second}: the if fails block must not run: {:?}",
            executor.outputs()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endpoint_flow_overflow_wins_over_ordinary_stage_error_as_503() {
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::task_owner::RunOwner;

    for (first, second) in [("plain", "overflow"), ("overflow", "plain")] {
        let program = forge::parser::parse(
            r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow competing
  gives Text

  stage plain
    result = reason "plain probe"
    give result

  stage overflowing
    result = reason "overflow probe"
    emit Item(n: 1)
    give result

endpoint wait() -> Text
  result = try competing() or "fallback"
  give result
"#,
        )
        .expect("parse");
        let (providers, mut started, senders) = flow_gate_provider();
        let bus = EventBus::new_shared(None);
        let (full_tx, _keep_full) = tokio::sync::mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Item", "full", None, full_tx.clone());
        full_tx
            .try_send(EventPayload {
                event_name: "Item".to_string(),
                args: Vec::new(),
                source_agent: "prefill".to_string(),
                fields: std::collections::HashMap::new(),
            })
            .expect("prefill full subscriber");
        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, providers, None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone())
            .with_stdout_echo(false);
        let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, server.build_router()).await;
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

        let client = reqwest::Client::new();
        let request = client.get(format!("http://127.0.0.1:{port}/wait")).send();
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                request,
                release_flow_in_order(first, second, &mut started, &senders, &owner, 1)
            )
        })
        .await
        .expect("the endpoint must answer");
        let response = response.expect("endpoint request");
        assert_eq!(
            response.status().as_u16(),
            503,
            "{first}-then-{second}: expected overflow to win"
        );
        let body = response.text().await.unwrap();
        assert!(body.contains("InboxOverflow"), "{body}");
        server_handle.abort();
    }
}

#[tokio::test]
async fn http_requests_after_system_overflow_report_it_and_non_emitters_still_work() {
    use std::sync::Arc;

    use forge::ast::TopLevel;
    use forge::config::SystemConfig;
    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::correlation_driver::CorrelationDriver;
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::instance_registry::InstanceRegistry;
    use forge::runtime::storage::ForgeStorage;
    use forge::runtime::system::SystemRuntime;

    let source = r#"#! boundary: server

event Item
  n: Number

agent keeper
  subscribe Item
  on start
    emit Item(n: 1)
    emit Item(n: 2)
    retire

endpoint notify() -> Text
  emit Item(n: 3)
  give "sent"

endpoint ping() -> Text
  give "pong"

system one
  use
    keeper: keeper
"#;
    let program = forge::parser::parse(source).expect("parse");
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("system declaration");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let bus = EventBus::new_shared(None);
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let config = SystemConfig {
        max_agents: None,
        max_memory_mb: None,
        inbox_capacity: Some(1),
    };
    let mut runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers.clone(),
        None,
        Some(&config),
    )
    .expect("runtime")
    .with_shared_infrastructure(bus.clone(), registry.clone());
    let lifecycle = runtime.ensure_lifecycle();
    let started = runtime.start().await;
    assert!(
        matches!(
            started,
            Err(forge::runtime::executor::RuntimeError::InboxOverflow { .. })
        ),
        "system start returned {started:?}"
    );
    assert!(lifecycle.is_terminated());
    assert!(
        bus.read().await.overflow_error().is_some(),
        "agent overflow must be recorded on the bus"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("corr.redb")).expect("storage"));
    let driver = CorrelationDriver::new(storage, Vec::new());
    let executor = TaskExecutor::new(program, providers, None)
        .with_event_bus(bus.clone())
        .with_correlation(driver, lifecycle);
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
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

    let client = reqwest::Client::new();
    let endpoint = client.get(format!("{base}/notify")).send().await.unwrap();
    assert_eq!(endpoint.status().as_u16(), 503);
    let body = endpoint.text().await.unwrap();
    assert!(body.contains("InboxOverflow"), "{body}");

    let approval = client
        .post(format!("{base}/webhook/approval"))
        .header("content-type", "application/json")
        .body(r#"{"request_id":"req-after-failure","approved":true,"comment":"ok"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(approval.status().as_u16(), 503);
    let body = approval.text().await.unwrap();
    assert!(body.contains("InboxOverflow"), "{body}");

    let ping = client.get(format!("{base}/ping")).send().await.unwrap();
    assert_eq!(ping.status().as_u16(), 200);
    assert_eq!(ping.text().await.unwrap(), "pong");

    server_handle.abort();
}

#[test]
fn spawned_children_and_grandchildren_keep_configured_capacity() {
    let dir = TempDir::new("spawn-capacity");
    let config = dir.file("forge.config.toml", &config_with_capacity("1"));
    let cases = [
        (
            "system-agent",
            "root",
            r#"event Item
  n: Number

agent root
  subscribe Item
  on start
    emit Item(n: 1)
    emit Item(n: 2)
    retire

system one
  use
    r: root
"#,
        ),
        (
            "child",
            "child",
            r#"event Item
  n: Number

agent child
  subscribe Item
  on start
    emit Item(n: 1)
    emit Item(n: 2)
    retire

agent root
  on start
    spawn child as "c"
    retire

system one
  use
    r: root
"#,
        ),
        (
            "grandchild",
            "grandchild",
            r#"event Item
  n: Number

agent grandchild
  subscribe Item
  on start
    emit Item(n: 1)
    emit Item(n: 2)
    retire

agent child
  on start
    spawn grandchild as "gc"
    retire

agent root
  on start
    spawn child as "c"
    retire

system one
  use
    r: root
"#,
        ),
    ];
    for (label, target, source) in cases {
        let program = dir.file(&format!("{label}.forge"), source);
        let output = forge(&config, &["run", program.to_str().unwrap()], false);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{label}: exit code mismatch; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("could not be delivered to agent '{target}'")),
            "{label}: wrong overflow target: {stderr}"
        );
        assert!(
            stderr.contains("inbox capacity 1 exceeded"),
            "{label}: configured capacity lost: {stderr}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_bus_still_reports_overflow_while_last_agent_finishes() {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use forge::ast::TopLevel;
    use forge::config::SystemConfig;
    use forge::llm::registry::ProviderRegistry;
    use forge::llm::{
        CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
    };
    use forge::runtime::confidence::{ConfidentValue, Value};
    use forge::runtime::executor::RuntimeError;
    use forge::runtime::instance_registry::InstanceRegistry;
    use forge::runtime::system::SystemRuntime;
    use forge::tracer::Tracer;

    struct GatedProvider {
        name: String,
        caps: ProviderCapabilities,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LLMProvider for GatedProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }
        async fn complete(
            &self,
            _req: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            let _ = self.entered.send(());
            self.release.notified().await;
            Ok(CompletionResponse {
                content: "done".to_string(),
                tool_calls: Vec::new(),
                tokens_in: 1,
                tokens_out: 1,
                latency_ms: 1,
                model_used: "gated-model".to_string(),
                provider_name: self.name.clone(),
                cost_usd: 0.0,
                confidence: forge::llm::AnswerConfidence::measured(0.85),
            })
        }
    }

    let source = r#"
use
  llm.reason

event Item
  n: Number

agent keeper
  subscribe Item
  on Item(n: Number)
    result = reason "wait"
    retire

system one
  use
    k: keeper
"#;
    let program = forge::parser::parse(source).expect("parse");
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("system declaration");
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let mut registry = ProviderRegistry::new("gated");
    registry.register(
        "gated",
        Arc::new(GatedProvider {
            name: "gated".to_string(),
            caps: ProviderCapabilities::default(),
            entered: entered_tx,
            release: release.clone(),
        }),
    );
    let config = SystemConfig {
        max_agents: None,
        max_memory_mb: None,
        inbox_capacity: Some(1),
    };
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry_handle = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        Arc::new(registry),
        Some(tracer.clone()),
        Some(&config),
    )
    .expect("runtime")
    .with_shared_infrastructure(bus.clone(), registry_handle);
    let owner = runtime.run_owner().clone();
    let (full_tx, _keep_full) = tokio::sync::mpsc::channel::<EventPayload>(1);
    bus.write()
        .await
        .subscribe_into("Overflow", "full", None, full_tx.clone());
    full_tx
        .try_send(EventPayload {
            event_name: "Overflow".to_string(),
            args: Vec::new(),
            source_agent: "prefill".to_string(),
            fields: std::collections::HashMap::new(),
        })
        .expect("prefill full subscriber");
    let run = tokio::spawn(async move { runtime.start().await });

    tokio::time::timeout(Duration::from_secs(2), async {
        while !tracer
            .captured_log()
            .iter()
            .any(|(name, v)| name == "AgentStarted" && v["agent"] == "keeper")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("keeper never started");

    let payload = EventPayload {
        event_name: "Item".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: std::collections::HashMap::from([(
            "n".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        )]),
    };
    assert_eq!(
        bus.read().await.publish(&payload),
        1,
        "first event must reach keeper"
    );
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .expect("keeper never entered its handler")
        .expect("provider gate closed");

    // Record the overflow only while holding the bus write guard: the full
    // subscriber was prefilled directly, so nothing recorded it earlier.
    let guard = bus.write().await;
    guard.publish(&EventPayload {
        event_name: "Overflow".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: std::collections::HashMap::new(),
    });
    assert!(
        guard.overflow_error().is_some(),
        "publishing to a full subscriber must record the overflow"
    );
    // The bounded stop needs the bus write lock, so the run cannot return
    // while the guard is held; the synchronous seal must already have happened.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !owner.is_stopped() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the overflow must seal the owner while the bus guard is held");
    drop(guard);
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("run did not finish")
        .expect("run task panicked");
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "run returned {result:?}"
    );
}

#[tokio::test]
async fn publish_with_full_and_healthy_subscribers_reports_partial_delivery() {
    use forge::runtime::executor::RuntimeError;

    let mut bus = EventBus::new(None);
    let (full_tx, _full_rx) = tokio::sync::mpsc::channel(1);
    let (healthy_tx, mut healthy_rx) = tokio::sync::mpsc::channel(4);
    bus.subscribe_into("Item", "full", None, full_tx);
    bus.subscribe_into("Item", "healthy", None, healthy_tx);

    let payload = EventPayload {
        event_name: "Item".to_string(),
        args: Vec::new(),
        source_agent: "emitter".to_string(),
        fields: std::collections::HashMap::new(),
    };

    assert_eq!(bus.publish(&payload), 2);
    assert_eq!(healthy_rx.recv().await.unwrap().event_name, "Item");
    assert!(bus.overflow_error().is_none(), "capacity 1 is not full yet");

    assert_eq!(bus.publish(&payload), 1);
    let err = bus.overflow_error().expect("full subscriber overflowed");
    match &err {
        RuntimeError::InboxOverflow {
            event,
            target,
            capacity,
            delivered,
            not_delivered,
            ..
        } => {
            assert_eq!(event, "Item");
            assert_eq!(target, "full");
            assert_eq!(*capacity, 1);
            assert_eq!(*delivered, 1);
            assert_eq!(*not_delivered, 1);
        }
        other => panic!("unexpected overflow error: {other:?}"),
    }
    let message = err.to_string();
    assert!(message.contains("InboxOverflow"), "{message}");
    assert!(message.contains("1 received the event"), "{message}");
    assert!(message.contains("1 did not receive the event"), "{message}");
    assert_eq!(healthy_rx.try_recv().unwrap().event_name, "Item");
    assert!(healthy_rx.try_recv().is_err());
}

#[test]
fn no_subscriber_and_retired_listener_are_not_overflows() {
    let dir = TempDir::new("not-overflow");
    let config = dir.file("forge.config.toml", MOCK_CONFIG);
    let no_subscriber = dir.file(
        "no-subscriber.forge",
        r#"event Ghost
  n: Number

agent keeper
  on start
    emit Ghost(n: 1)
    retire

system one
  use
    keeper: keeper
"#,
    );
    let output = forge(&config, &["run", no_subscriber.to_str().unwrap()], false);
    assert_exit(&output, 0);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("InboxOverflow"));

    let retired = dir.file(
        "retired.forge",
        r#"event Go
  n: Number

event Gone
  n: Number

event Late
  n: Number

agent listener
  subscribe Go
  on Go(n: Number)
    emit Gone(n: 1)
    retire

agent emitter
  subscribe Gone
  on start
    emit Go(n: 1)
  on Gone(n: Number)
    emit Late(n: 1)
    retire

system one
  use
    listener: listener
    emitter: emitter
"#,
    );
    let output = forge(&config, &["run", retired.to_str().unwrap()], false);
    assert_exit(&output, 0);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("InboxOverflow"));

    let mut bus = EventBus::new(None);
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    drop(rx);
    bus.subscribe_into("Ping", "retired", None, tx);
    let payload = EventPayload {
        event_name: "Ping".to_string(),
        args: Vec::new(),
        source_agent: "src".to_string(),
        fields: std::collections::HashMap::new(),
    };
    assert_eq!(bus.publish(&payload), 0);
    assert!(bus.overflow_error().is_none());
}

#[test]
fn overflow_then_all_agents_retire_still_fails_repeatedly() {
    let dir = TempDir::new("retire-race");
    let config = dir.file("forge.config.toml", MOCK_CONFIG);
    let program = dir.file("program.forge", &self_publisher_source(65, true));
    for iteration in 0..25 {
        let output = forge(
            &config,
            &["run", "--json", program.to_str().unwrap()],
            false,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "iteration {iteration}: stderr {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = json(&output);
        assert_eq!(doc["status"], "error", "iteration {iteration}");
        assert!(
            doc["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("InboxOverflow"),
            "iteration {iteration}: {doc}"
        );
    }
}

#[test]
fn overflow_under_warden_restart_does_not_restart_and_exits_one() {
    let dir = TempDir::new("warden-overflow");
    let config = dir.file("forge.config.toml", MOCK_CONFIG);
    let program = dir.file("program.forge", &source_with_warden(65));
    let output = forge(&config, &["run", program.to_str().unwrap()], true);
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("InboxOverflow"), "{stderr}");
    assert!(
        !stderr.contains("WardenRestarted"),
        "overflow must not trigger a warden restart: {stderr}"
    );
    assert!(
        !stderr.contains("\"event\":\"ward_action\""),
        "warden policy must not run for overflow: {stderr}"
    );
}

#[tokio::test]
async fn standalone_warden_wakes_on_overflow_with_idle_agents() {
    use std::future::Future;
    use std::sync::Arc;

    use forge::ast::TopLevel;
    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::RuntimeError;
    use forge::runtime::warded::WardedRuntime;

    let program = forge::parser::parse(
        r#"event Other
  n: Number

agent sleeper
  subscribe Other
  on Other(n: Number)
    say "awake"

warden boss
  manages [sleeper]
  on crash: restart, self
"#,
    )
    .expect("parse");
    let warden_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) => Some(w.clone()),
            _ => None,
        })
        .expect("warden declaration");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let mut runtime = WardedRuntime::new(warden_decl, &program, providers, None);
    runtime.spawn_all().await.expect("spawn agents");
    let bus = runtime.event_bus().clone();
    let (tx, _keep_full) = tokio::sync::mpsc::channel(1);
    {
        let mut guard = bus.write().await;
        guard.subscribe_into("Overflow", "full", None, tx);
    }

    let mut run = Box::pin(runtime.run());
    // Poll once so the warden is parked in its select with every agent idle.
    std::future::poll_fn(|cx| {
        assert!(
            run.as_mut().poll(cx).is_pending(),
            "warden returned before the overflow"
        );
        std::task::Poll::Ready(())
    })
    .await;

    {
        let guard = bus.read().await;
        let payload = EventPayload {
            event_name: "Overflow".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields: std::collections::HashMap::new(),
        };
        assert_eq!(guard.publish(&payload), 1, "first delivery fills the inbox");
        assert_eq!(guard.publish(&payload), 0, "second delivery overflows");
    }

    let result = tokio::time::timeout(std::time::Duration::from_secs(1), run)
        .await
        .expect("standalone warden did not wake for the overflow");
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "warden returned {result:?}"
    );
}

#[tokio::test]
async fn endpoint_emit_into_full_inbox_returns_503_and_system_keeps_running() {
    use std::sync::Arc;
    use std::time::Duration;

    use forge::ast::TopLevel;
    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;
    use forge::runtime::instance_registry::InstanceRegistry;
    use forge::runtime::system::SystemRuntime;
    use forge::tracer::Tracer;

    let source = r#"#! boundary: server

event Ping
  n: Number

agent listener
  subscribe Ping
  on Ping(n: Number)
    say "heard {n}"

endpoint ring(n: Number) -> Text
  emit Ping(n: n)
  give "sent"

system one
  use
    listener: listener
"#;
    let program = forge::parser::parse(source).expect("parse");
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("system declaration");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(None);
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers.clone(),
        Some(tracer.clone()),
        None,
    )
    .expect("system runtime")
    .with_shared_infrastructure(bus.clone(), registry);
    let system_handle = tokio::spawn(async move { runtime.start().await });

    // Wait until the living agent holds its subscription.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if bus
                .read()
                .await
                .subscription_info()
                .iter()
                .any(|s| s.event_name == "Ping" && s.agent_id == "listener")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("listener never subscribed");

    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()));
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });

    // Make a second subscriber's inbox full without going through the bus.
    let (full_tx, mut full_rx) = tokio::sync::mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into("Ping", "full", None, full_tx.clone());
    full_tx
        .try_send(EventPayload {
            event_name: "Ping".to_string(),
            args: Vec::new(),
            source_agent: "prefill".to_string(),
            fields: std::collections::HashMap::new(),
        })
        .expect("prefill full subscriber");

    let client = reqwest::Client::new();
    let first = client
        .get(format!("{base}/ring?n=1"))
        .send()
        .await
        .expect("first request");
    assert_eq!(first.status().as_u16(), 503);
    let body = first.text().await.unwrap();
    assert!(body.contains("InboxOverflow"), "{body}");
    assert!(body.contains("partial delivery"), "{body}");
    assert!(
        bus.read().await.overflow_error().is_none(),
        "endpoint emit must not record a terminal overflow"
    );

    // Free the full subscriber and check the server still serves its agent.
    let _ = full_rx.try_recv();
    let second = client
        .get(format!("{base}/ring?n=2"))
        .send()
        .await
        .expect("second request");
    assert_eq!(second.status().as_u16(), 200);
    assert_eq!(second.text().await.unwrap(), "sent");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let heard = tracer
                .captured_log()
                .iter()
                .any(|(name, v)| name == "say" && v["text"] == "heard 2");
            if heard {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("living agent never received the later request");

    server_handle.abort();
    system_handle.abort();
}

#[tokio::test]
async fn fn_main_emit_into_full_inbox_fails_the_run() {
    use std::sync::Arc;

    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::{RuntimeError, TaskExecutor};

    let program = forge::parser::parse(
        "event Item
  n: Number

fn main
  emit Item(n: 1)
",
    )
    .expect("parse");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let bus = EventBus::new_shared(None);
    let (full_tx, _keep_full) = tokio::sync::mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into("Item", "full", None, full_tx.clone());
    full_tx
        .try_send(EventPayload {
            event_name: "Item".to_string(),
            args: Vec::new(),
            source_agent: "prefill".to_string(),
            fields: std::collections::HashMap::new(),
        })
        .expect("prefill full subscriber");
    let executor = TaskExecutor::new(program, providers, None).with_event_bus(bus.clone());
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "fn main returned {result:?}"
    );
    assert!(
        bus.read().await.overflow_error().is_none(),
        "fn main emit must not record a terminal overflow"
    );
}

#[tokio::test]
async fn each_run_starts_with_a_fresh_overflow_latch() {
    use std::sync::Arc;

    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::{RuntimeError, TaskExecutor};

    let program = forge::parser::parse(
        "event Item
  n: Number

fn main
  emit Item(n: 1)
",
    )
    .expect("parse");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let bus = EventBus::new_shared(None);
    let (_full_tx, mut full_rx) = prefilled_full_subscriber(&bus, "Item").await;
    let executor = TaskExecutor::new(program, providers, None)
        .with_event_bus(bus.clone())
        .with_stdout_echo(false);

    let first = executor.run().await;
    assert!(
        matches!(first, Err(RuntimeError::InboxOverflow { .. })),
        "first run returned {first:?}"
    );
    full_rx.try_recv().expect("prefill was still queued");

    let second = executor.run().await;
    assert!(second.is_ok(), "second run returned {second:?}");
    assert_eq!(
        full_rx
            .try_recv()
            .expect("second run delivered its emit")
            .event_name,
        "Item"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overflow_and_blocked_owned_task_stop_once_within_one_deadline() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::{RuntimeError, TaskExecutor};
    use forge::runtime::task_owner::RunOwner;

    let program = forge::parser::parse(
        "event Item
  n: Number

fn main
  emit Item(n: 1)
",
    )
    .expect("parse");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let bus = EventBus::new_shared(None);
    let _full = prefilled_full_subscriber(&bus, "Item").await;
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, None)
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocked = owner
        .try_spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        })
        .expect("blocked task admitted");
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("blocked task must start")
        .expect("entered channel");
    assert_eq!(owner.running(), 1);

    let started = Instant::now();
    let result = executor.run().await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "run returned {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "two stop deadlines would take about 6 s, took {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(2),
        "the blocked owned task must hold the one stop to its deadline: {elapsed:?}"
    );

    let _ = release_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), blocked)
        .await
        .expect("blocked task released")
        .expect("blocked task join");
}

#[tokio::test]
async fn task_history_listener_never_records_an_overflow_with_capacity_one() {
    use std::collections::HashMap;
    use std::sync::Arc;

    use forge::runtime::confidence::{ConfidentValue, Value};
    use forge::runtime::task_history_aggregator::{spawn_task_listener, TaskHistoryAggregator};

    let bus = EventBus::new_shared_with_capacity(None, 1);
    let aggregator = Arc::new(tokio::sync::RwLock::new(TaskHistoryAggregator::new(100)));
    let listener = spawn_task_listener(bus.clone(), aggregator.clone()).await;

    let mut fields = HashMap::new();
    for (name, value) in [
        ("task_id", Value::Text("task".to_string())),
        ("repo", Value::Text("repo".to_string())),
        ("outcome", Value::Text("merged".to_string())),
        ("review_rounds", Value::Number(1.0)),
        ("time_to_merge", Value::Number(1.0)),
        ("ci_passed_first_try", Value::Bool(true)),
        ("reverted_within_7d", Value::Bool(false)),
    ] {
        fields.insert(name.to_string(), ConfidentValue::deterministic(value));
    }
    let payload = EventPayload {
        event_name: "TaskCompleted".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    };

    // 80 back-to-back publishes overflow the fixed 64-slot internal channel
    // while the capacity-one configured inbox is irrelevant to statistics.
    let outcome = {
        let guard = bus.read().await;
        let mut outcome = guard.publish_unrecorded(&payload);
        for _ in 1..80 {
            outcome = guard.publish_unrecorded(&payload);
        }
        outcome
    };
    assert_eq!(
        outcome.not_delivered, 0,
        "internal listener must not count as did not receive"
    );
    assert!(
        outcome.overflow.is_none(),
        "internal listener full must not be an overflow: {:?}",
        outcome.overflow
    );
    assert!(
        bus.read().await.overflow_error().is_none(),
        "internal listener must never record a terminal overflow"
    );

    listener.abort();
    let _ = aggregator;
}

#[tokio::test]
async fn http_overflow_returns_503_and_server_still_answers_next_request() {
    use std::sync::Arc;

    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::TaskExecutor;
    use forge::runtime::http_server::ForgeServer;

    let program = forge::parser::parse(
        r#"#! boundary: server

endpoint ping() -> Text
  give "pong"
"#,
    )
    .expect("parse");
    let providers = Arc::new(
        ProviderRegistry::from_config(forge::config::ForgeConfig::default_mock_config()).unwrap(),
    );
    let executor = TaskExecutor::new(program, providers, None);
    let bus = EventBus::new_shared(None);
    let (tx, _keep_rx) = tokio::sync::mpsc::channel(1);
    {
        let mut guard = bus.write().await;
        guard.subscribe_into("ApprovalResponse", "slow", None, tx);
        let payload = EventPayload {
            event_name: "ApprovalResponse".to_string(),
            args: Vec::new(),
            source_agent: "prefill".to_string(),
            fields: std::collections::HashMap::new(),
        };
        assert_eq!(guard.publish(&payload), 1);
    }
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/webhook/approval"))
        .header("content-type", "application/json")
        .body(r#"{"request_id":"req-1","approved":true,"comment":"ok"}"#)
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 503);
    let body = resp.text().await.unwrap();
    assert!(body.contains("ApprovalResponse"), "{body}");
    assert!(body.contains("partial delivery"), "{body}");
    assert!(
        bus.read().await.overflow_error().is_none(),
        "HTTP ingress must not record a terminal overflow"
    );

    let next = reqwest::get(format!("{base}/ping"))
        .await
        .expect("next request");
    assert_eq!(next.status().as_u16(), 200);
    assert_eq!(next.text().await.unwrap(), "pong");
}
