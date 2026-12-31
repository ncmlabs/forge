// FORGE transition condition tests (#835) — runtime behavior of `when` on
// state transitions: evaluation time, edge order, truth, errors and locking.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use forge::ast::*;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::RuntimeError;
use forge::runtime::state_machine::StateMachine;
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::warded::WardedRuntime;
use forge::tracer::Tracer;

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

fn build_agent(
    src: &str,
    agent: &str,
    states: &str,
    storage: Option<SharedStorage>,
    tracer: Option<Tracer>,
) -> AgentProcess {
    let program = parse_program(src);
    let decl = agent_decl(&program, agent);
    let state_decl = states_decl(&program, states);
    AgentProcess::new(
        decl,
        Some(&state_decl),
        mock_registry(),
        tracer,
        program,
        storage,
        None,
        None,
    )
    .with_source(src.to_string())
}

fn agent_from(src: &str, agent: &str, states: &str) -> AgentProcess {
    build_agent(src, agent, states, None, None)
}

fn current_state(agent: &AgentProcess) -> String {
    agent
        .context()
        .lock()
        .unwrap()
        .state_machine
        .as_ref()
        .unwrap()
        .current
        .clone()
}

fn memory_text(agent: &AgentProcess, field: &str) -> String {
    let ctx = agent.context().lock().unwrap();
    let value = ctx
        .memory
        .get(field)
        .unwrap_or_else(|| panic!("missing memory field '{field}'"));
    format!("{}", value.value)
}

fn flow_error(err: RuntimeError) -> String {
    match err {
        RuntimeError::FlowError(message) => message,
        other => panic!("expected FlowError, got {other:?}"),
    }
}

// ── Truth and false ──────────────────────────────────────────────────────────

#[tokio::test]
async fn false_condition_stops_transition_and_handler() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
    say "should not run"
"#;
    let tracer = Tracer::with_capture();
    let agent = build_agent(src, "worker", "Life", None, Some(tracer.clone()));
    let err = agent
        .dispatch("start", HashMap::new())
        .await
        .expect_err("false condition must fail the handler");
    let message = flow_error(err);
    assert!(
        message.contains("no transition from 'idle' to 'busy'"),
        "{message}"
    );
    assert!(message.contains("condition"), "{message}");
    assert!(message.contains("is false"), "{message}");
    assert!(message.contains("line 2"), "{message}");
    assert_eq!(current_state(&agent), "idle");
    assert!(
        agent.outputs().is_empty(),
        "handler continued after the failed transition: {:?}",
        agent.outputs()
    );
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, v)| {
            name == "HandlerCompleted" && v["handler"] == "start" && v["status"] == "error"
        }),
        "failed handler must be traced as an error: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|(name, v)| name == "HandlerCompleted" && v["status"] == "success"),
        "no success trace for a failed handler: {log:?}"
    );
}

#[tokio::test]
async fn false_condition_without_attached_source_still_reports_a_position() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let program = parse_program(src);
    let decl = agent_decl(&program, "worker");
    let state_decl = states_decl(&program, "Life");
    let agent = AgentProcess::new(
        decl,
        Some(&state_decl),
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("condition"), "{message}");
    assert!(message.contains("is false"), "{message}");
    assert!(message.contains(" at bytes "), "{message}");
}

#[tokio::test]
async fn true_condition_permits_transition_and_lifecycle_stays_stale_in_handler() {
    let src = r#"states Life
  idle -> busy when 1 < 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
    say "state={lifecycle}"
"#;
    let agent = agent_from(src, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("true condition permits the transition");
    assert_eq!(current_state(&agent), "busy");
    assert_eq!(
        agent.outputs(),
        vec!["state=idle".to_string()],
        "the handler still sees the lifecycle value from before the transition"
    );
}

#[tokio::test]
async fn truth_test_matches_if_and_requires() {
    // Non-bool values use the same truthiness rule as `if`/`requires`.
    let src = r#"states Life
  idle -> busy when memory.label
  busy -> idle

agent worker
  lifecycle: Life
  memory
    label: Text
  on go
    transition to busy
    say "moved"
"#;
    let agent = agent_from(src, "worker", "Life");
    agent.context().lock().unwrap().memory.set(
        "label",
        ConfidentValue::deterministic(Value::Text("x".into())),
    );
    agent
        .dispatch("go", HashMap::new())
        .await
        .expect("non-empty text is truthy");
    assert_eq!(current_state(&agent), "busy");

    let agent = agent_from(src, "worker", "Life");
    let err = agent.dispatch("go", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("is false"), "{message}");
    assert_eq!(current_state(&agent), "idle");
}

// ── Time of evaluation ───────────────────────────────────────────────────────

#[tokio::test]
async fn memory_written_before_transition_is_seen() {
    let src = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
  on go
    memory.ready = true
    transition to busy
    say "moved"
"#;
    let agent = agent_from(src, "worker", "Life");
    agent
        .dispatch("go", HashMap::new())
        .await
        .expect("write before the transition is visible to its condition");
    assert_eq!(current_state(&agent), "busy");
    assert_eq!(memory_text(&agent, "ready"), "true");
    assert_eq!(agent.outputs(), vec!["moved".to_string()]);
}

#[tokio::test]
async fn memory_written_after_transition_does_not_count() {
    let src = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
  on go
    transition to busy
    memory.ready = true
    say "moved"
"#;
    let agent = agent_from(src, "worker", "Life");
    let err = agent.dispatch("go", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("is false"), "{message}");
    assert_eq!(current_state(&agent), "idle");
    assert_eq!(
        memory_text(&agent, "ready"),
        "false",
        "the handler stopped before the later write"
    );
    assert!(agent.outputs().is_empty());
}

// ── Edge order and self-transitions ──────────────────────────────────────────

#[tokio::test]
async fn first_true_condition_permits_and_skips_later_edges() {
    let src = r#"states Life
  idle -> busy when 1 < 2
  idle -> busy when 1 / 0 == 1
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let agent = agent_from(src, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("the search stops at the first true condition");
    assert_eq!(current_state(&agent), "busy");
}

#[tokio::test]
async fn false_then_true_edge_permits_the_transition() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  idle -> busy when 1 < 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let agent = agent_from(src, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("the second edge to the same target permits the transition");
    assert_eq!(current_state(&agent), "busy");
}

#[tokio::test]
async fn error_in_condition_ends_search_and_propagates_unchanged() {
    let src = r#"states Life
  idle -> busy when 1 / 0 == 1
  idle -> busy when 1 < 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
    say "should not run"
"#;
    let agent = agent_from(src, "worker", "Life");
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    assert!(
        matches!(err, RuntimeError::DivisionByZero),
        "condition error must propagate unchanged: {err:?}"
    );
    assert_eq!(current_state(&agent), "idle");
    assert!(agent.outputs().is_empty());
}

#[tokio::test]
async fn all_matching_edges_false_name_each_false_condition_position() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  idle -> busy when 2 > 3
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let agent = agent_from(src, "worker", "Life");
    let err = agent.dispatch("start", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(
        message.contains("no transition from 'idle' to 'busy'"),
        "{message}"
    );
    assert_eq!(
        message.matches("is false").count(),
        2,
        "every false condition is named: {message}"
    );
    assert!(message.contains("line 2"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert_eq!(current_state(&agent), "idle");
}

#[tokio::test]
async fn unconditional_edge_permits_before_or_after_false_conditions() {
    let false_then_unconditional = r#"states Life
  idle -> busy when 1 > 2
  idle -> busy
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let agent = agent_from(false_then_unconditional, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("unconditional edge after a false condition permits");
    assert_eq!(current_state(&agent), "busy");

    let unconditional_then_false = r#"states Life
  idle -> busy
  idle -> busy when 1 > 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy
"#;
    let agent = agent_from(unconditional_then_false, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("unconditional edge before a conditional edge permits");
    assert_eq!(current_state(&agent), "busy");
}

#[tokio::test]
async fn self_transition_is_an_ordinary_edge() {
    let src = r#"states Loop
  idle -> idle when memory.ok
  idle -> done

agent worker
  lifecycle: Loop
  memory
    ok: Bool
  on tick
    transition to idle
    say "ticked"
"#;
    let agent = agent_from(src, "worker", "Loop");
    agent
        .context()
        .lock()
        .unwrap()
        .memory
        .set("ok", ConfidentValue::deterministic(Value::Bool(true)));
    agent
        .dispatch("tick", HashMap::new())
        .await
        .expect("true self-transition succeeds");
    assert_eq!(current_state(&agent), "idle");
    assert_eq!(agent.outputs(), vec!["ticked".to_string()]);

    agent
        .context()
        .lock()
        .unwrap()
        .memory
        .set("ok", ConfidentValue::deterministic(Value::Bool(false)));
    let err = agent.dispatch("tick", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(
        message.contains("no transition from 'idle' to 'idle'"),
        "{message}"
    );
    assert!(message.contains("condition"), "{message}");
    assert_eq!(current_state(&agent), "idle");
    assert_eq!(
        agent.outputs(),
        vec!["ticked".to_string()],
        "the second handler stopped at the failed transition"
    );
}

#[test]
fn state_machine_keeps_conditions_and_refuses_blind_transition() {
    let program =
        parse_program("states Life\n  idle -> busy when 1 < 2\n  idle -> busy\n  busy -> idle\n");
    let decl = states_decl(&program, "Life");
    let sm = StateMachine::new(&decl);
    assert_eq!(sm.current, "idle");
    let edges = &sm.graph["idle"];
    assert_eq!(edges.len(), 2);
    assert!(edges[0].condition.is_some());
    assert!(edges[1].condition.is_none());
    // `transition` only accepts unconditional edges; a conditional edge must
    // be evaluated by the executor, never applied blindly.
    let conditional_only =
        parse_program("states Life\n  idle -> busy when 1 < 2\n  busy -> idle\n");
    let decl = states_decl(&conditional_only, "Life");
    let mut sm = StateMachine::new(&decl);
    assert!(sm.transition("busy").is_err());
    assert_eq!(sm.current, "idle");
}

// ── Unsure values and errors ─────────────────────────────────────────────────

#[tokio::test]
async fn unsure_condition_is_an_error_whether_true_or_false() {
    let src = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
  on go
    transition to busy
    say "moved"
"#;
    for value in [true, false] {
        let agent = agent_from(src, "worker", "Life");
        agent
            .context()
            .lock()
            .unwrap()
            .memory
            .set("ready", ConfidentValue::from_llm(Value::Bool(value), 0.5));
        let err = agent.dispatch("go", HashMap::new()).await.unwrap_err();
        let message = flow_error(err);
        assert!(
            message.contains("condition") && message.contains("not sure"),
            "value {value}: {message}"
        );
        assert!(message.contains("line 2"), "value {value}: {message}");
        assert!(
            !message.contains("is false"),
            "unsure is not reported as false: {message}"
        );
        assert_eq!(current_state(&agent), "idle");
        assert!(agent.outputs().is_empty());
    }
}

// ── Pure functions and built-ins in conditions ───────────────────────────────

#[tokio::test]
async fn pure_function_and_pure_builtin_work_in_conditions() {
    let src = r#"pure is_ready
  needs score: Number
  gives Bool
  do
    give score >= 2

states Life
  idle -> busy when is_ready(memory.score)
  busy -> idle when text.to_number(memory.raw) >= 2
  idle -> done

agent worker
  lifecycle: Life
  memory
    score: Number
    raw: Text
  on start
    memory.score = 2
    transition to busy
    say "moved"
"#;
    let agent = agent_from(src, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("pure function condition passes");
    assert_eq!(current_state(&agent), "busy");

    let src_builtin = r#"states Life
  idle -> busy when text.to_number(memory.raw) >= 2
  busy -> idle

agent worker
  lifecycle: Life
  memory
    raw: Text
  on start
    memory.raw = "2"
    transition to busy
    say "moved"
"#;
    let agent = agent_from(src_builtin, "worker", "Life");
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("pure built-in condition passes");
    assert_eq!(current_state(&agent), "busy");
}

// ── Refusal keeps earlier writes and persistence ─────────────────────────────

#[tokio::test]
async fn refusal_keeps_earlier_writes_and_stored_lifecycle_across_restart() {
    let src = r#"states Life
  idle -> working
  working -> busy when memory.score >= 10
  busy -> working

agent worker
  lifecycle: Life
  memory persistent
    score: Number
  on start
    transition to working
  on submit
    memory.score = 5
    transition to busy
    say "busy now"
"#;
    let dir = tempfile::tempdir().unwrap();
    let storage: SharedStorage =
        Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());

    let agent = build_agent(src, "worker", "Life", Some(storage.clone()), None);
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("start transitions to working");
    assert_eq!(current_state(&agent), "working");
    assert_eq!(
        storage.get("agent:worker:lifecycle").unwrap().as_deref(),
        Some("working")
    );

    let err = agent.dispatch("submit", HashMap::new()).await.unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("is false"), "{message}");
    assert_eq!(current_state(&agent), "working");
    assert_eq!(memory_text(&agent, "score"), "5");
    assert!(agent.outputs().is_empty());
    assert_eq!(
        storage.get("agent:worker:lifecycle").unwrap().as_deref(),
        Some("working"),
        "a refused transition must not store a new lifecycle state"
    );
    let stored_memory = storage
        .get("agent:worker:memory")
        .unwrap()
        .expect("persistent memory written before the refusal");
    assert!(
        stored_memory.contains("\"score\"") && stored_memory.contains("5.0"),
        "earlier persistent memory write must survive: {stored_memory}"
    );

    // Restart from storage: old lifecycle and the earlier memory write remain.
    let restarted = build_agent(src, "worker", "Life", Some(storage.clone()), None);
    assert_eq!(current_state(&restarted), "working");
    assert_eq!(memory_text(&restarted, "score"), "5");
    let err = restarted
        .dispatch("submit", HashMap::new())
        .await
        .unwrap_err();
    let message = flow_error(err);
    assert!(message.contains("is false"), "{message}");
    assert_eq!(current_state(&restarted), "working");
}

// ── Another task changes the state during evaluation ─────────────────────────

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
async fn state_changed_by_another_task_during_evaluation_is_error() {
    let src = concurrent_transition_source();
    let agent = agent_from(&src, "worker", "Life");
    let (slow, jump) = tokio::join!(
        agent.dispatch("slow", HashMap::new()),
        agent.dispatch("jump", HashMap::new()),
    );
    jump.expect("jump handler transitions unconditionally");
    let err = slow.expect_err("the slow transition must not silently succeed");
    let message = flow_error(err);
    assert!(
        message.contains("no transition from 'waiting' to 'done'"),
        "{message}"
    );
    assert!(message.contains("state changed to 'running'"), "{message}");
    assert!(message.contains("condition"), "{message}");
    assert_eq!(current_state(&agent), "running");
    assert_eq!(memory_text(&agent, "allow"), "true");
}

// ── Warden ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn warden_treats_failed_transition_as_handler_error() {
    let src = r#"states Life
  idle -> busy when 1 > 2
  busy -> idle

agent worker
  lifecycle: Life
  on start
    transition to busy

warden boss
  manages [worker]
  on crash: escalate, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
"#;
    let program = parse_program(src);
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut escalated_rx = bus
        .write()
        .await
        .subscribe("WardenEscalated", "test-observer", None);
    runtime.spawn_all().await.expect("agent spawns");
    tokio::time::timeout(Duration::from_secs(5), runtime.run())
        .await
        .expect("supervisor returned after escalation")
        .expect("graceful escalation keeps the runtime running");
    let event = tokio::time::timeout(Duration::from_secs(5), escalated_rx.recv())
        .await
        .expect("WardenEscalated event")
        .expect("event channel open");
    assert_eq!(event.event_name, "WardenEscalated");
    match event.fields.get("cause").map(|v| &v.value) {
        Some(Value::Text(cause)) => assert_eq!(cause, "crash"),
        other => panic!("expected crash cause, got {other:?}"),
    }
    let log = tracer.captured_log();
    assert!(
        log.iter()
            .any(|(name, v)| name == "ward_action" && v["failure_type"] == "Crash"),
        "warden must record a Crash action: {log:?}"
    );
    assert!(
        log.iter().any(|(name, v)| {
            name == "HandlerCompleted"
                && v["agent"] == "worker"
                && v["handler"] == "start"
                && v["status"] == "error"
        }),
        "the failed handler is traced as an error: {log:?}"
    );
}
