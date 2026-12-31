// Regression tests for #579: `max_retries ... then escalate` ends the
// supervision group with one terminal escalation instead of probing forever.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use forge::ast::{FailureType, Program, SystemDecl, TopLevel, WardResponse, WardenDecl};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentSignal;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::EventPayload;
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

async fn poll_once<F: Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(move |cx| Poll::Ready(fut.as_mut().poll(cx))).await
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_completion_accepts_a_later_wake() {
    let src = r#"agent alpha
  on start
    say "done"

system normal
  use
    a: alpha
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let mut runtime = SystemRuntime::new(
        &decl,
        &program,
        mock_providers(),
        Some(Tracer::with_capture()),
        None,
    )
    .expect("system runtime builds");
    let lifecycle = runtime.ensure_lifecycle();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("normal completion timed out");
    assert!(result.is_ok(), "normal system run failed: {result:?}");
    assert!(
        !lifecycle.is_terminated(),
        "normal completion must not terminate the lifecycle"
    );
    let handle = lifecycle
        .rehydrate_or_spawn("a")
        .await
        .expect("normal completion must still accept a wake");
    assert_eq!(handle.alias, "a");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stop_is_bounded_when_the_registry_lock_is_held() {
    let src = r#"event Trigger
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

system breaker
  use
    work: worker
"#;
    let program = parse_program(src);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &decl,
        &program,
        mock_providers(),
        Some(tracer.clone()),
        None,
    )
    .expect("system runtime builds");
    let senders = runtime.collect_signal_senders();
    let worker_tx = senders
        .read()
        .await
        .get("worker")
        .cloned()
        .expect("worker signal sender");
    let registry = runtime.instance_registry().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if tracer
                .captured_log()
                .iter()
                .any(|(name, value)| name == "AgentStarted" && value["agent"] == "worker")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker agent did not start");

    let guard = registry.read().await;
    worker_tx
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    // STOP_JOIN_LIMIT (2s) + SHUTDOWN_JOIN_LIMIT (3s) + 1s.
    let result = tokio::time::timeout(Duration::from_secs(6), system)
        .await
        .expect("terminal stop was not bounded while the registry lock was held")
        .unwrap();
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    drop(guard);
}

// Guards: a finished unsupervised agent is unregistered without waiting for the
// registry lock, so the monitor still returns a warden's terminal error while
// someone holds the registry read guard.
// Fails on the base commit: the monitor awaits `write().await.unregister`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsupervised_unregister_does_not_wait_for_the_registry_lock() {
    let src = r#"event Trigger
  n: Number

event Finish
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

agent orphan
  subscribe Finish
  on Finish(n: Number)
    requires n < 0 on fail: crash
    say "orphan=alive"

system breaker
  use
    work: worker
    o: orphan
"#;
    let tracer = Tracer::with_capture();
    let runtime = build_system(src, Some(tracer.clone()));
    let senders = runtime.collect_signal_senders();
    let worker_tx = senders
        .read()
        .await
        .get("worker")
        .cloned()
        .expect("worker signal sender");
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let log = tracer.captured_log();
            let worker_started = log
                .iter()
                .any(|(name, value)| name == "AgentStarted" && value["agent"] == "worker");
            let orphan_started = log
                .iter()
                .any(|(name, value)| name == "AgentStarted" && value["agent"] == "orphan");
            if worker_started && orphan_started {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("agents did not start");

    let guard = registry.read().await;
    assert_eq!(bus.read().await.publish(&payload("Finish")), 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ended = tracer.captured_log().iter().any(|(name, value)| {
                name == "AgentShutdown" && value["agent"] == "orphan" && value["reason"] == "error"
            });
            if ended {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("orphan agent did not end");

    worker_tx
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    // STOP_JOIN_LIMIT (2s) + SHUTDOWN_JOIN_LIMIT (3s) + 1s, as in
    // `terminal_stop_is_bounded_when_the_registry_lock_is_held`.
    let result = tokio::time::timeout(Duration::from_secs(6), system)
        .await
        .expect("unsupervised unregister waited for the registry lock")
        .unwrap();
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    drop(guard);
}

// Guards: finished detached results are awaited outside the registry lock and
// recorded through `try_write`, so the monitor still returns a warden's
// terminal error while someone holds the registry read guard.
// Fails on the base commit: `record_detached_result` awaits `write()`.
#[tokio::test(start_paused = true)]
async fn detached_result_recording_does_not_wait_for_the_registry_lock() {
    const CHILDREN: usize = 130;
    let spawns: String = (0..CHILDREN)
        .map(|i| format!("    spawn child as \"c{i}\"\n"))
        .collect();
    let src = format!(
        r#"event Trigger
  n: Number

event Idle
  n: Number

agent child
  on start
    retire

agent short
  on start
    say "short-done"

agent parent
  subscribe Idle
  on start
{spawns}  on Idle(n: Number)
    say "parent idle"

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

warden quiet
  manages [short]
  on crash: restart, self

system breaker
  use
    work: worker
    s: short
    p: parent
"#
    );
    // `short`/`quiet` finish before the detached block: their warded-handle
    // await consumes one cooperative step, so the monitor yields in the
    // detached-handle await instead of while a pending lock acquire holds the
    // write permit.
    let tracer = Tracer::with_capture();
    let runtime = build_system(&src, Some(tracer.clone()));
    let senders = runtime.collect_signal_senders();
    let worker_tx = senders
        .read()
        .await
        .get("worker")
        .cloned()
        .expect("worker signal sender");
    let registry = runtime.instance_registry().clone();
    let owner = runtime.run_owner().clone();
    let mut system = Box::pin(runtime.start());

    let poll = poll_once(system.as_mut()).await;
    assert!(
        poll.is_pending(),
        "system finished before its monitor loop began"
    );

    // Let the parent spawn all detached children and let every child retire.
    let mut all_retired = false;
    for _ in 0..100_000 {
        let retired = tracer
            .captured_log()
            .iter()
            .filter(|(name, value)| {
                name == "AgentShutdown" && value["agent"] == "child" && value["reason"] == "retire"
            })
            .count();
        if retired >= CHILDREN {
            all_retired = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(all_retired, "detached children did not all retire");

    let mut all_finished = false;
    for _ in 0..100_000 {
        let running = {
            let mut reg = registry.write().await;
            reg.detached_running()
        };
        if running == 0 {
            all_finished = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(all_finished, "detached child handles did not all finish");

    // Wake the monitor. Awaiting the finished detached handles is cooperative:
    // with more than one task budget's worth of handles it yields inside the
    // result-reading loop, after taking the first lock and before recording.
    tokio::time::advance(Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    let poll = poll_once(system.as_mut()).await;
    assert!(
        poll.is_pending(),
        "monitor did not yield while reading the finished detached handles"
    );

    // The cooperative budget that suspended the monitor is shared with this
    // task; yielding gets a fresh budget before taking the read guard.
    tokio::task::yield_now().await;
    let guard = registry.read().await;
    worker_tx
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let mut warden_gave_up = false;
    for _ in 0..100_000 {
        if owner.is_stopped() {
            warden_gave_up = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(warden_gave_up, "warden did not give up");

    // Drive time forward until the system returns, up to the same 6s bound as
    // `terminal_stop_is_bounded_when_the_registry_lock_is_held`.
    let step = Duration::from_millis(50);
    let mut simulated = Duration::ZERO;
    let outcome = loop {
        match poll_once(system.as_mut()).await {
            Poll::Ready(result) => break Some(result),
            Poll::Pending => {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                simulated += step;
                if simulated > Duration::from_secs(6) {
                    break None;
                }
                tokio::time::advance(step).await;
            }
        }
    };
    drop(guard);
    let result = outcome.expect("detached result recording waited for the registry lock");
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_snapshot_keeps_the_tripped_state_after_the_window_expires() {
    let src = r#"event Stay
  n: Number

agent worker
  subscribe Stay
  on Stay(n: Number)
    say "worker"
  on start
    say "ready"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 1 per 1s then escalate
"#;
    let program = parse_program(src);
    let decl = warden_decl(&program, "boss");
    let tracer = Tracer::with_capture();
    let snapshots: SharedWardenSnapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let mut runtime = WardedRuntime::new(decl, &program, mock_providers(), Some(tracer.clone()))
        .with_shared_snapshots(snapshots.clone());
    let registry = runtime.instance_registry().clone();
    let signal_tx = runtime.signal_sender();
    runtime.spawn_all().await.unwrap();
    let warden = tokio::spawn(async move { runtime.run().await });

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if tracer
                .captured_log()
                .iter()
                .any(|(name, value)| name == "AgentStarted" && value["agent"] == "worker")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker agent did not start");

    // Holding the registry lock makes stop_agents wait STOP_JOIN_LIMIT (2s),
    // which is longer than the 1s rolling window, so the snapshot is published
    // after the window has expired.
    let guard = registry.read().await;
    signal_tx
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), warden)
        .await
        .expect("warden did not return the retry-limit error")
        .unwrap();
    assert!(
        matches!(result, Err(RuntimeError::RetryLimitExceeded { .. })),
        "expected RetryLimitExceeded, got {result:?}"
    );
    drop(guard);

    let snaps = snapshots.read().await;
    assert_eq!(snaps.len(), 1);
    assert!(
        snaps[0].circuit_breaker_tripped,
        "the final snapshot forgot the tripped state: {:?}",
        *snaps
    );
}
