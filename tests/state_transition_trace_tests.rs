// FORGE state transition trace tests (#838) — one `StateTransition` frame
// per `transition to` attempt, with lineage identity, a refusal reason and no
// payload text or run-summary/cost impact.

use std::collections::HashMap;
use std::path::Path;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use forge::ast::*;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::{AgentProcess, AgentSignal};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::cost_aggregator::{spawn_cost_listener, CostAggregator, SharedCostAggregator};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::warded::WardedRuntime;
use forge::tracer::Tracer;
use tokio::sync::RwLock;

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
        .unwrap_or_else(|| panic!("missing agent '{name}'"))
}

fn states_decl(program: &Program, name: &str) -> StatesDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::States(s) if s.name.node == name => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing states '{name}'"))
}

fn warden_decl(program: &Program, name: &str) -> WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing warden '{name}'"))
}

fn mock_registry() -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new("mock"))
}

fn priced_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock")
        .with_default("ok")
        .with_cost(Some(1.0), Some(1.0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(mock));
    Arc::new(registry)
}

fn build_agent(src: &str, agent: &str, states: &str, tracer: Option<Tracer>) -> AgentProcess {
    let program = parse_program(src);
    let decl = agent_decl(&program, agent);
    let state_decl = states_decl(&program, states);
    AgentProcess::new(
        decl,
        Some(&state_decl),
        mock_registry(),
        tracer,
        program,
        None,
        None,
        None,
    )
    .with_source(src.to_string())
}

fn frames(tracer: &Tracer, event: &str) -> Vec<serde_json::Value> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == event)
        .map(|(_, value)| value)
        .collect()
}

fn transition_events(tracer: &Tracer) -> Vec<serde_json::Value> {
    frames(tracer, "StateTransition")
}

fn flow_error(err: RuntimeError) -> String {
    match err {
        RuntimeError::FlowError(message) => message,
        other => panic!("expected FlowError, got {other:?}"),
    }
}

fn assert_transition_event(
    event: &serde_json::Value,
    agent: &str,
    from: &str,
    to: &str,
    outcome: &str,
    reason: Option<&str>,
) {
    assert_eq!(event["event"], "StateTransition", "{event}");
    assert_eq!(event["agent"], agent, "{event}");
    assert_eq!(event["from"], from, "{event}");
    assert_eq!(event["to"], to, "{event}");
    assert_eq!(event["outcome"], outcome, "{event}");
    match reason {
        Some(reason) => assert_eq!(event["reason"], reason, "{event}"),
        None => assert!(
            event.get("reason").is_none(),
            "a changed transition carries no reason: {event}"
        ),
    }
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn publish_event(bus: &SharedEventBus, event_name: &str) {
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

// ── Changed transitions ─────────────────────────────────────────────────────

#[tokio::test]
async fn changed_transition_emits_one_identity_stamped_event() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  idle -> busy
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", Some(tracer.clone()));
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("the unconditional edge permits the transition");

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "one event per attempt: {events:?}");
    let event = &events[0];
    assert_transition_event(event, "worker", "idle", "busy", "changed", None);
    let identity = agent.identity();
    assert_eq!(event["instance_id"], identity.instance_id.to_string());
    assert_eq!(event["attempt"], identity.attempt);
    assert_eq!(event["attempt"], 1);
    assert!(event.get("previous_instance_id").is_none());

    let total = tracer.stats().snapshot().total();
    assert_eq!(total.llm_calls, 0);
    assert_eq!(total.tokens_in, 0);
    assert_eq!(total.tokens_out, 0);
    assert_eq!(total.cost_usd, 0.0);
    assert_eq!(total.warden_events, 0);
}

// ── Refusal reasons ─────────────────────────────────────────────────────────

#[tokio::test]
async fn missing_edge_refusal_is_traced() {
    let src = r#"states Life
  idle -> busy
  busy -> done

agent worker
  lifecycle: Life
  on start
    transition to done
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", Some(tracer.clone()));
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(
        message.contains("no transition from 'idle' to 'done'"),
        "{message}"
    );

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_transition_event(
        &events[0],
        "worker",
        "idle",
        "done",
        "refused",
        Some("no_such_transition"),
    );
    let ctx = agent.context().lock().unwrap();
    assert_eq!(ctx.state_machine.as_ref().unwrap().current, "idle");
}

#[tokio::test]
async fn false_conditions_emit_one_refusal_for_all_matching_edges() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  idle -> busy when 2 > 3
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", Some(tracer.clone()));
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("is false"), "{message}");

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_transition_event(
        &events[0],
        "worker",
        "idle",
        "busy",
        "refused",
        Some("condition_false"),
    );
}

#[tokio::test]
async fn unsure_condition_refusal_is_traced() {
    let src = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
  on start
    transition to busy
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", Some(tracer.clone()));
    agent
        .context()
        .lock()
        .unwrap()
        .memory
        .set("ready", ConfidentValue::from_llm(Value::Bool(true), 0.5));
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("not sure"), "{message}");

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_transition_event(
        &events[0],
        "worker",
        "idle",
        "busy",
        "refused",
        Some("condition_unsure"),
    );
}

#[tokio::test]
async fn unknown_condition_refusal_says_unknown_and_keeps_reason() {
    let src = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
  on start
    transition to busy
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", Some(tracer.clone()));
    agent
        .context()
        .lock()
        .unwrap()
        .memory
        .set("ready", ConfidentValue::unknown(Value::Bool(true)));
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("confidence unknown"), "{message}");
    assert!(!message.contains("(confidence 0"), "{message}");

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_transition_event(
        &events[0],
        "worker",
        "idle",
        "busy",
        "refused",
        Some("condition_unsure"),
    );
}

#[tokio::test]
async fn condition_error_refusal_carries_no_condition_or_error_text() {
    const SECRET: &str = "SECRET_VALUE_838";
    let src = format!(
        r#"states Life
  idle -> busy when text.to_number(memory.raw) >= 2
  busy -> idle

agent worker
  lifecycle: Life
  memory
    raw: Text
  on start
    memory.raw = "{SECRET}"
    transition to busy
"#
    );
    let tracer = Tracer::with_capture();
    let agent = build_agent(&src, "worker", "Life", Some(tracer.clone()));
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(
        message.contains(SECRET) && message.contains("text.to_number"),
        "the runtime error itself stays unchanged: {message}"
    );

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_transition_event(
        event,
        "worker",
        "idle",
        "busy",
        "refused",
        Some("condition_error"),
    );
    let serialized = event.to_string();
    assert!(
        !serialized.contains(SECRET),
        "trace leaked memory content: {serialized}"
    );
    assert!(
        !serialized.contains("to_number"),
        "trace leaked condition text: {serialized}"
    );
}

fn concurrent_transition_source() -> String {
    let items = (1..=200)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"states Life
  waiting -> done when slow(memory.allow)
  waiting -> running
  running -> done

pure slow
  needs allow: Bool
  gives Bool
  do
    total = 0
    for i in [{items}]
      total = total + i
    give allow

agent worker
  lifecycle: Life
  memory
    allow: Bool
  on slow
    memory.allow = true
    transition to done
  on jump
    transition to running
"#
    )
}

#[tokio::test]
async fn state_changed_during_condition_evaluation_traces_refusal() {
    let src = concurrent_transition_source();
    let tracer = Tracer::with_capture();
    let agent = build_agent(&src, "worker", "Life", Some(tracer.clone()));
    let (slow, jump) = tokio::join!(
        agent.dispatch("slow", HashMap::new()),
        agent.dispatch("jump", HashMap::new()),
    );
    jump.expect("jump handler transitions unconditionally");
    let err = slow.expect_err("the slow transition must not silently succeed");
    let message = flow_error(err);
    assert!(message.contains("state changed to 'running'"), "{message}");

    let events = transition_events(&tracer);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_transition_event(&events[0], "worker", "waiting", "running", "changed", None);
    assert_transition_event(
        &events[1],
        "worker",
        "waiting",
        "done",
        "refused",
        Some("state_changed"),
    );
}

// ── No event outside an agent lifecycle ─────────────────────────────────────

#[tokio::test]
async fn transition_outside_agent_or_without_lifecycle_is_not_traced() {
    let tracer = Tracer::with_capture();
    let program = parse_program(
        r#"states Life
  idle -> busy

fn main
  transition to busy
"#,
    );
    let err = TaskExecutor::new(program, mock_registry(), Some(tracer.clone()))
        .with_stdout_echo(false)
        .run()
        .await
        .expect_err("transition outside an agent must fail");
    assert!(
        matches!(&err, RuntimeError::Unsupported(message) if message.contains("outside agent")),
        "{err:?}"
    );
    assert!(transition_events(&tracer).is_empty());

    let src = r#"agent worker
  on start
    transition to busy
"#;
    let program = parse_program(src);
    let decl = agent_decl(&program, "worker");
    let agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    )
    .with_source(src.to_string());
    let err = agent
        .dispatch("start", HashMap::new())
        .await
        .expect_err("transition without a lifecycle must fail");
    assert!(
        matches!(&err, RuntimeError::Unsupported(message) if message.contains("without lifecycle")),
        "{err:?}"
    );
    assert!(transition_events(&tracer).is_empty());
}

// ── Identity across a warden restart ────────────────────────────────────────

const RESTART_SOURCE: &str = r#"event Trigger
  n: Number

states Life
  idle -> ready

agent worker
  lifecycle: Life
  subscribe Trigger
  on Trigger
    transition to ready

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system s
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_attempt_transition_carries_restart_lineage_identity() {
    let program = parse_program(RESTART_SOURCE);
    let warden = warden_decl(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(warden, &program, mock_registry(), Some(tracer.clone()));
    runtime.spawn_all().await.expect("spawn worker");
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    wait_until("first worker attempt and subscription", || {
        frames(&tracer, "AgentStarted")
            .iter()
            .any(|frame| frame["agent"] == "worker")
    })
    .await;
    publish_event(&bus, "Trigger").await;
    wait_until("first transition event", || {
        !transition_events(&tracer).is_empty()
    })
    .await;

    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .expect("send crash");
    wait_until("worker replacement", || {
        frames(&tracer, "AgentStarted")
            .iter()
            .filter(|frame| frame["agent"] == "worker")
            .count()
            >= 2
    })
    .await;
    publish_event(&bus, "Trigger").await;
    wait_until("second transition event", || {
        transition_events(&tracer).len() >= 2
    })
    .await;

    signals
        .send(AgentSignal::Shutdown)
        .await
        .expect("send shutdown");
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor task join");
    assert!(result.is_ok(), "supervisor returned an error: {result:?}");

    let started: Vec<_> = frames(&tracer, "AgentStarted")
        .into_iter()
        .filter(|frame| frame["agent"] == "worker")
        .collect();
    assert!(started.len() >= 2, "{started:?}");
    let events = transition_events(&tracer);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_transition_event(&events[0], "worker", "idle", "ready", "changed", None);
    assert_transition_event(&events[1], "worker", "idle", "ready", "changed", None);
    for event in &events {
        assert_eq!(event["agent"], "worker", "{event}");
    }
    assert_eq!(events[0]["attempt"], 1, "{}", events[0]);
    assert_eq!(events[0]["instance_id"], started[0]["instance_id"]);
    assert!(events[0].get("previous_instance_id").is_none());
    assert_eq!(events[1]["attempt"], 2, "{}", events[1]);
    assert_eq!(events[1]["instance_id"], started[1]["instance_id"]);
    assert_eq!(events[1]["previous_instance_id"], started[0]["instance_id"]);
}

// ── Live trace / observer consumer ──────────────────────────────────────────

const LIVE_SOURCE: &str = r#"use
  llm.reason

states Life
  idle -> busy
  busy -> idle

agent worker
  lifecycle: Life
  on start
    answer = reason "transition trace live probe"
    transition to busy
    say answer
"#;

#[tokio::test]
async fn live_trace_consumer_ignores_state_transition_and_keeps_totals() {
    let program = parse_program(LIVE_SOURCE);
    let decl = agent_decl(&program, "worker");
    let states = states_decl(&program, "Life");
    let (events_tx, mut rx) = tokio::sync::broadcast::channel::<String>(64);
    let tracer = Tracer::with_live(events_tx.clone());
    let mut agent = AgentProcess::new(
        decl,
        Some(&states),
        priced_registry(),
        Some(tracer),
        program,
        None,
        None,
        None,
    )
    .with_source(LIVE_SOURCE.to_string())
    .with_stdout_echo(false);
    let aggregator: SharedCostAggregator = Arc::new(RwLock::new(CostAggregator::new()));
    let listener = spawn_cost_listener(events_tx.subscribe(), aggregator.clone());

    agent.run().await.expect("agent run");

    let mut raw_frames = Vec::new();
    while let Ok(json) = rx.try_recv() {
        raw_frames.push(
            serde_json::from_str::<serde_json::Value>(&json).expect("live trace frame is JSON"),
        );
    }
    let transitions: Vec<_> = raw_frames
        .iter()
        .filter(|frame| frame["event"] == "StateTransition")
        .collect();
    assert_eq!(transitions.len(), 1, "{raw_frames:?}");
    assert_transition_event(transitions[0], "worker", "idle", "busy", "changed", None);
    let identity = agent.identity();
    assert_eq!(
        transitions[0]["instance_id"],
        identity.instance_id.to_string()
    );
    assert_eq!(transitions[0]["attempt"], 1);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if aggregator.read().await.total_calls >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cost listener did not receive the llm_response event");
    let agg = aggregator.read().await;
    assert_eq!(
        agg.total_calls, 1,
        "StateTransition must not be counted as an LLM call: {:?}",
        agg.total_calls
    );
    assert!(agg.total_cost_usd > 0.0, "cost was not aggregated");
    assert_eq!(
        agg.by_agent.len(),
        1,
        "only the llm_response event names an agent bucket: {:?}",
        agg.by_agent.keys().collect::<Vec<_>>()
    );
    let worker = agg.by_agent.get("worker").expect("worker cost row");
    assert_eq!(worker.calls, 1);
    assert!(worker.cost_usd > 0.0);
    drop(agg);
    listener.abort();
}

// ── CLI trace / --json consumers ────────────────────────────────────────────

const CLI_SOURCE: &str = r#"states Life
  idle -> ready
  ready -> idle

agent worker
  lifecycle: Life
  on start
    requires lifecycle == idle
    transition to ready
    say "moved"
    retire

system s
  use
    w: worker
"#;

fn write_mock_config(root: &Path) {
    std::fs::write(
        root.join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .expect("write config");
}

async fn run_forge(root: &Path, args: &[&str]) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command.args(args).current_dir(root).kill_on_drop(true);
    for key in [
        "FORGE_CONFIG",
        "FORGE_APP_CONFIG",
        "FORGE_PROVIDER",
        "FORGE_MOCK",
        "FORGE_BUDGET",
        "FORGE_OUTPUT",
        "FORGE_TRACE",
        "FORGE_STORAGE_ROOT",
        "FORGE_HANDLER_TIMEOUT_SECS",
    ] {
        command.env_remove(key);
    }
    tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .unwrap_or_else(|_| panic!("forge {args:?} timed out"))
        .expect("failed to execute forge binary")
}

fn stderr_transitions(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|frame| frame["event"] == "StateTransition")
        .collect()
}

#[tokio::test]
async fn forge_trace_and_json_report_state_transition_without_adding_cost() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_mock_config(dir.path());
    std::fs::write(dir.path().join("transition.forge"), CLI_SOURCE).expect("write program");

    let plain = run_forge(dir.path(), &["trace", "transition.forge"]).await;
    assert_eq!(
        plain.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&plain.stdout),
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(
        String::from_utf8_lossy(&plain.stdout).contains("moved"),
        "stdout: {}",
        String::from_utf8_lossy(&plain.stdout)
    );
    let transitions = stderr_transitions(&plain);
    assert_eq!(
        transitions.len(),
        1,
        "stderr: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let event = &transitions[0];
    assert_transition_event(event, "worker", "idle", "ready", "changed", None);
    let instance_id = event["instance_id"].as_str().expect("instance_id");
    assert!(
        uuid::Uuid::parse_str(instance_id).is_ok(),
        "instance_id must be a UUID: {instance_id}"
    );
    assert_eq!(event["attempt"], 1);
    assert!(event.get("previous_instance_id").is_none());

    let json = run_forge(dir.path(), &["trace", "--json", "transition.forge"]).await;
    assert_eq!(
        json.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("stdout must be one JSON document");
    assert_eq!(doc["command"], "trace");
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["output"], serde_json::json!(["moved"]));
    assert_eq!(doc["data"]["summary"]["llm_calls"], 0);
    assert_eq!(doc["data"]["summary"]["tokens_in"], 0);
    assert_eq!(doc["data"]["summary"]["tokens_out"], 0);
    assert_eq!(doc["data"]["summary"]["cost_usd"], 0.0);
    assert_eq!(doc["cost"], 0.0);
    let transitions = stderr_transitions(&json);
    assert_eq!(transitions.len(), 1, "{transitions:?}");
    assert_transition_event(&transitions[0], "worker", "idle", "ready", "changed", None);
}
