// Regression tests for #579: `max_retries ... then escalate` ends the
// supervision group with one terminal escalation instead of probing forever.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use forge::ast::{FailureType, Program, SystemDecl, TopLevel, WardResponse, WardenDecl};
use forge::config::ForgeConfig;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::RuntimeError;
use forge::runtime::system::SystemRuntime;
use forge::runtime::warded::{SharedWardenSnapshots, WardedRuntime};
use forge::runtime::warden::{FailureSignal, Warden};
use forge::tracer::Tracer;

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

fn retry_source(max_retries: u32) -> String {
    format!(
        r#"event Probe
  n: Number

agent worker
  subscribe Probe
  on start
    say "before-crash"
    emit Probe(n: 1)
  on Probe(n: Number)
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
  max_retries {max_retries} per 10s then escalate

system breaker
  use
    work: worker
"#
    )
}

fn build_system(src: &str, tracer: Option<Tracer>) -> SystemRuntime {
    let program = parse_program(src);
    let decl = system_decl(&program);
    SystemRuntime::new(&decl, &program, mock_providers(), tracer, None)
        .expect("system runtime builds")
}

async fn publish_with_n(bus: &SharedEventBus, event_name: &str, n: f64) {
    let mut fields = HashMap::new();
    fields.insert(
        "n".to_string(),
        ConfidentValue::deterministic(Value::Number(n)),
    );
    let bus_guard = bus.read().await;
    bus_guard.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    });
}

async fn subscription_count(bus: &SharedEventBus, event_name: &str, agent_id: &str) -> usize {
    bus.read()
        .await
        .subscription_info()
        .iter()
        .filter(|s| s.event_name == event_name && s.agent_id == agent_id)
        .count()
}

async fn wait_for<F, Fut>(what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if cond().await {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct PendingProvider {
    inner: MockProvider,
    blocked: AtomicBool,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    dropped: std::sync::mpsc::Sender<()>,
}

struct DropSignal(std::sync::mpsc::Sender<()>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[async_trait]
impl LLMProvider for PendingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let _drop = DropSignal(self.dropped.clone());
        if !self.blocked.swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        std::future::pending::<()>().await;
        unreachable!()
    }
}

fn pending_provider_registry(
    entered_tx: tokio::sync::oneshot::Sender<()>,
    dropped_tx: std::sync::mpsc::Sender<()>,
) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("pending");
    registry.register(
        "pending",
        Arc::new(PendingProvider {
            inner: MockProvider::new("pending"),
            blocked: AtomicBool::new(false),
            entered: Mutex::new(Some(entered_tx)),
            dropped: dropped_tx,
        }),
    );
    Arc::new(registry)
}

fn ward_action_count(tracer: &Tracer, response: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| {
            name == "ward_action" && value["response"].as_str() == Some(response)
        })
        .count()
}

fn no_spawn_after_escalate(tracer: &Tracer, agent: &str) {
    let log = tracer.captured_log();
    let escalate_index = log
        .iter()
        .position(|(name, value)| {
            name == "ward_action" && value["response"].as_str() == Some("Escalate")
        })
        .expect("the trace must contain the terminal Escalate");
    let spawned_after: Vec<_> = log
        .iter()
        .skip(escalate_index + 1)
        .filter(|(name, value)| name == "AgentStarted" && value["agent"].as_str() == Some(agent))
        .collect();
    assert!(
        spawned_after.is_empty(),
        "an agent was spawned after the terminal Escalate: {spawned_after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_cap_returns_error_and_traces_one_restart_and_one_escalate() {
    let tracer = Tracer::with_capture();
    let runtime = build_system(&retry_source(2), Some(tracer.clone()));

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the system run must end at the retry cap");
    let err = result.expect_err("the system run must return the retry-limit error");
    match &err {
        RuntimeError::RetryLimitExceeded {
            warden,
            agent,
            retries,
            window,
        } => {
            assert_eq!(warden, "boss");
            assert_eq!(agent, "worker");
            assert_eq!(*retries, 2);
            assert_eq!(window, "10s");
        }
        other => panic!("expected RetryLimitExceeded, got {other:?}"),
    }
    assert_eq!(
        err.to_string(),
        "warden 'boss': agent 'worker' failed 2 times within 10s; escalated"
    );
    assert_eq!(ward_action_count(&tracer, "Restart"), 1);
    assert_eq!(ward_action_count(&tracer, "Escalate"), 1);
    no_spawn_after_escalate(&tracer, "worker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_cap_ends_a_system_with_idle_subscribed_agents() {
    let src = r#"event Probe
  n: Number

event Ping
  n: Number

agent worker
  subscribe Probe
  on start
    emit Probe(n: 1)
  on Probe(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

agent sibling
  subscribe Ping
  on Ping(n: Number)
    say "sibling"

agent bystander
  subscribe Ping
  on Ping(n: Number)
    say "bystander"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 2 per 10s then escalate

warden watcher
  manages [sibling]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system breaker
  use
    work: worker
    sib: sibling
    by: bystander
"#;
    let tracer = Tracer::with_capture();
    let runtime = build_system(src, Some(tracer.clone()));
    let instances = runtime.instance_registry().clone();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("an idle subscribed agent must not keep the system alive");
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    assert!(
        instances.read().await.find_all().is_empty(),
        "remaining system agents were not stopped and unregistered"
    );
    assert_eq!(ward_action_count(&tracer, "Restart"), 1);
    assert_eq!(ward_action_count(&tracer, "Escalate"), 1);
    no_spawn_after_escalate(&tracer, "worker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_and_one_thresholds_escalate_on_the_first_failure() {
    for max_retries in [0u32, 1] {
        let tracer = Tracer::with_capture();
        let runtime = build_system(&retry_source(max_retries), Some(tracer.clone()));

        let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
            .await
            .unwrap_or_else(|_| panic!("max_retries {max_retries} did not terminate"));
        let err = result.expect_err("the retry cap must trip on the first failure");
        match &err {
            RuntimeError::RetryLimitExceeded {
                retries, window, ..
            } => {
                assert_eq!(*retries, 1, "max_retries {max_retries}");
                assert_eq!(window, "10s");
            }
            other => panic!("max_retries {max_retries}: unexpected error {other:?}"),
        }
        assert_eq!(
            ward_action_count(&tracer, "Restart"),
            0,
            "max_retries {max_retries} must not restart"
        );
        assert_eq!(ward_action_count(&tracer, "Escalate"), 1);
        no_spawn_after_escalate(&tracer, "worker");
    }
}

#[test]
fn window_expiry_between_failures_does_not_trip_the_breaker() {
    let src = r#"agent worker
  on start
    say "ready"

warden boss
  manages [worker]
  on crash: restart, self
  max_retries 2 per 1s then escalate
"#;
    let program = parse_program(src);
    let decl = warden_decl(&program, "boss");
    let mut warden = Warden::new(decl, None);
    let signal = FailureSignal {
        agent_name: "worker".to_string(),
        failure_type: FailureType::Crash,
        detail: "crash".to_string(),
    };

    assert_eq!(
        warden.handle_failure(&signal, &[], 1_000).unwrap().response,
        WardResponse::Restart
    );
    // 1.5s later the first failure is outside the 1s window, so this is the
    // only failure in the window and must not trip the cap.
    assert_eq!(
        warden.handle_failure(&signal, &[], 2_500).unwrap().response,
        WardResponse::Restart
    );
    assert!(!warden.circuit_breaker_tripped(2_500));

    // A second failure inside the window trips it.
    assert_eq!(
        warden.handle_failure(&signal, &[], 2_600).unwrap().response,
        WardResponse::Escalate
    );
    assert!(warden.circuit_breaker_tripped(2_600));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trip_keeps_the_snapshot_and_rejects_a_later_wake() {
    let snapshots: SharedWardenSnapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let runtime = build_system(&retry_source(2), Some(Tracer::with_capture()))
        .with_shared_warden_snapshots(snapshots.clone());
    let registry = runtime.instance_registry().clone();
    let lifecycle = {
        let mut runtime = runtime;
        let lifecycle = runtime.ensure_lifecycle();
        let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
            .await
            .expect("the system run must end at the retry cap");
        assert!(result.is_err(), "expected the retry-limit error");
        lifecycle
    };

    let snaps = snapshots.read().await;
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].name, "boss");
    assert!(snaps[0].circuit_breaker_tripped);
    assert!(snaps[0].degraded_agents.iter().any(|a| a == "worker"));
    drop(snaps);

    let error = lifecycle
        .rehydrate_or_spawn("work")
        .await
        .expect_err("a wake after system termination must be rejected");
    assert!(
        error.to_string().contains("terminated"),
        "unexpected wake error: {error}"
    );
    assert!(
        registry.read().await.find_all().is_empty(),
        "a rejected wake must not spawn an agent"
    );
}

#[tokio::test]
async fn cli_run_json_retry_limit_exits_one_with_output_and_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("retry.forge");
    std::fs::write(&program, retry_source(2)).expect("write program");

    let output = tokio::time::timeout(Duration::from_secs(20), async {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.arg("run")
            .arg("--json")
            .arg(&program)
            .current_dir(dir.path())
            .env("FORGE_MOCK", "1")
            .env_remove("FORGE_CONFIG")
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("FORGE_STORAGE_ROOT")
            .env_remove("FORGE_OUTPUT")
            .kill_on_drop(true);
        cmd.output().await.expect("run forge binary")
    })
    .await
    .expect("forge run timed out instead of exiting at the retry cap");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"));
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "run");
    assert_eq!(doc["error"]["type"], "runtime");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("failed 2 times within 10s; escalated")),
        "unexpected error envelope: {doc}"
    );
    let output_lines = doc["data"]["output"].as_array().expect("output array");
    assert!(
        output_lines.iter().any(|line| line == "before-crash"),
        "earlier say output missing from the envelope: {doc}"
    );
    let summary = doc["data"]["summary"].as_object().expect("summary object");
    assert!(summary.contains_key("llm_calls"));
    assert!(summary.contains_key("cost_usd"));
    assert_eq!(summary["warden_events"].as_u64(), Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_rehydrated_agent_is_stopped_when_the_system_terminates() {
    let src = r#"use
  llm.reason

event Trigger
  n: Number

event Retire
  n: Number

event Work
  n: Number

agent worker
  subscribe Trigger
  on Trigger(n: Number)
    requires n < 0 on fail: crash
    say "worker=alive"

agent target
  subscribe Retire
  subscribe Work
  on Retire(n: Number)
    retire
  on Work(n: Number)
    result = reason "block forever"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 2 per 10s then escalate

system breaker
  use
    work: worker
    target: target
"#;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
    let program = parse_program(src);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(
        &decl,
        &program,
        pending_provider_registry(entered_tx, dropped_tx),
        Some(tracer.clone()),
        None,
    )
    .expect("system runtime builds");
    let lifecycle = runtime.ensure_lifecycle();
    let instances = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    wait_for("the initial target subscription", || {
        let bus = &bus;
        async move { subscription_count(bus, "Retire", "target").await == 1 }
    })
    .await;
    publish_with_n(&bus, "Retire", 1.0).await;
    wait_for("the initial target to retire", || {
        let instances = &instances;
        async move { instances.read().await.find_by_name("target").is_empty() }
    })
    .await;

    lifecycle
        .rehydrate_or_spawn("target")
        .await
        .expect("the wake rehydrates the retired target");
    wait_for("the rehydrated target subscription", || {
        let bus = &bus;
        async move { subscription_count(bus, "Work", "target").await == 1 }
    })
    .await;
    publish_with_n(&bus, "Work", 1.0).await;
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("the rehydrated target never entered its blocking handler")
        .unwrap();

    publish_with_n(&bus, "Trigger", 1.0).await;
    wait_for("the warden restart", || {
        let tracer = &tracer;
        async move {
            tracer
                .captured_log()
                .iter()
                .filter(|(name, v)| name == "AgentStarted" && v["agent"] == "worker")
                .count()
                >= 2
        }
    })
    .await;
    publish_with_n(&bus, "Trigger", 1.0).await;

    let result = tokio::time::timeout(Duration::from_secs(10), system)
        .await
        .expect("the system did not terminate at the retry cap")
        .unwrap();
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    assert!(
        instances.read().await.find_all().is_empty(),
        "a wake-rehydrated agent is still in the registry: {:?}",
        instances.read().await.find_all()
    );
    dropped_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the wake-rehydrated agent task is still running");
    assert_eq!(
        subscription_count(&bus, "Work", "target").await,
        0,
        "the wake-rehydrated agent is still subscribed to the bus"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aborting_a_warden_task_stops_its_agents_and_clears_the_registry() {
    let src = r#"use
  llm.reason

agent worker
  subscribe Stay
  on start
    result = reason "block forever"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
"#;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
    let program = parse_program(src);
    let decl = warden_decl(&program, "boss");
    let mut runtime = WardedRuntime::new(
        decl,
        &program,
        pending_provider_registry(entered_tx, dropped_tx),
        Some(Tracer::with_capture()),
    );
    let instances = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    runtime.spawn_all().await.unwrap();
    let warden = tokio::spawn(async move { runtime.run().await });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("the agent never entered its pending handler")
        .unwrap();
    assert_eq!(instances.read().await.find_by_name("worker").len(), 1);

    warden.abort();
    let _ = warden.await;

    dropped_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the aborted warden left its agent task running");
    wait_for(
        "the instance registry to forget the aborted warden's agent",
        || {
            let instances = &instances;
            async move { instances.read().await.find_by_name("worker").is_empty() }
        },
    )
    .await;
    assert_eq!(
        subscription_count(&bus, "Stay", "worker").await,
        0,
        "the aborted warden left its agent subscribed to the bus"
    );
}

#[test]
fn terminal_escalate_trace_reports_the_group_count() {
    let src = r#"agent a
  on start
    say "a"

agent b
  on start
    say "b"

warden boss
  manages [a, b]
  on crash: restart, self
  max_retries 2 per 10s then escalate
"#;
    let program = parse_program(src);
    let decl = warden_decl(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut warden = Warden::new(decl, Some(tracer.clone()));
    let crash = |agent: &str| FailureSignal {
        agent_name: agent.to_string(),
        failure_type: FailureType::Crash,
        detail: "crash".to_string(),
    };

    assert_eq!(
        warden
            .handle_failure(&crash("a"), &[], 1_000)
            .unwrap()
            .response,
        WardResponse::Restart
    );
    let terminal = warden.handle_failure(&crash("b"), &[], 2_000).unwrap();
    assert_eq!(terminal.response, WardResponse::Escalate);
    let escalate_count = tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "ward_action"
                && v["response"].as_str() == Some("Escalate")
                && v["retry_count"].as_u64() == Some(2)
        })
        .count();
    assert_eq!(
        escalate_count,
        1,
        "the terminal Escalate must trace the group count 2: {:?}",
        tracer.captured_log()
    );
}
