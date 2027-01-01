// FORGE warden event publication tests — issue #703.
// Covers the runtime publication of WardenRestarted / WardenEscalated and
// their best-effort, non-blocking terminal delivery.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use forge::ast::*;
use forge::diagnostic::DiagnosticKind;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentSignal, TurnRecord};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::{RunRecord, RuntimeError};
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::{AgentBlueprint, WardedRuntime};
use forge::tracer::Tracer;
use forge::types::ConfidenceSource;
use tokio::sync::{mpsc, Barrier};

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

fn agent_decl(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("source must declare agent '{name}'"))
}

fn warden_decl(program: &Program, name: &str) -> WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("source must declare warden '{name}'"))
}

fn mock_registry() -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new("mock"))
}

async fn subscribe(
    bus: &SharedEventBus,
    event_name: &str,
    agent_id: &str,
) -> mpsc::Receiver<EventPayload> {
    bus.write().await.subscribe(event_name, agent_id, None)
}

async fn recv_event(rx: &mut mpsc::Receiver<EventPayload>) -> EventPayload {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("event channel closed before the expected event")
}

fn drain_events(rx: &mut mpsc::Receiver<EventPayload>) -> Vec<EventPayload> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

async fn publish_event(bus: &SharedEventBus, event_name: &str, fields: HashMap<String, Value>) {
    let fields = fields
        .into_iter()
        .map(|(name, value)| (name, ConfidentValue::deterministic(value)))
        .collect();
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    });
}

fn assert_schema(event: &EventPayload, name: &str) {
    assert_eq!(event.event_name, name);
    assert!(
        event.args.is_empty(),
        "warden events carry no positional args"
    );
    assert!(
        event.source_agent.starts_with("warden:"),
        "warden events come from the supervisor: {}",
        event.source_agent
    );
    let schema = reserved_event_fields(name).expect("reserved event schema");
    assert_eq!(
        event.fields.len(),
        schema.len(),
        "every schema field present, no extras: {:?}",
        event.fields
    );
    for (field, type_name) in schema {
        let value = event
            .fields
            .get(*field)
            .unwrap_or_else(|| panic!("missing field '{field}' in {name}"));
        assert_eq!(value.confidence, Some(1.0), "{field} must be deterministic");
        assert_eq!(value.source, ConfidenceSource::Deterministic);
        match type_name {
            TypeName::Number => assert!(
                matches!(value.value, Value::Number(_)),
                "{field} must be Number, got {:?}",
                value.value
            ),
            TypeName::Bool => assert!(
                matches!(value.value, Value::Bool(_)),
                "{field} must be Bool, got {:?}",
                value.value
            ),
            TypeName::Text => assert!(
                matches!(value.value, Value::Text(_)),
                "{field} must be Text, got {:?}",
                value.value
            ),
            other => panic!("unexpected schema type for {field}: {other:?}"),
        }
    }
}

fn text(event: &EventPayload, field: &str) -> String {
    match &event
        .fields
        .get(field)
        .unwrap_or_else(|| panic!("missing field '{field}'"))
        .value
    {
        Value::Text(value) => value.clone(),
        other => panic!("{field} is not Text: {other:?}"),
    }
}

fn number(event: &EventPayload, field: &str) -> f64 {
    match &event
        .fields
        .get(field)
        .unwrap_or_else(|| panic!("missing field '{field}'"))
        .value
    {
        Value::Number(value) => *value,
        other => panic!("{field} is not Number: {other:?}"),
    }
}

fn boolean(event: &EventPayload, field: &str) -> bool {
    match &event
        .fields
        .get(field)
        .unwrap_or_else(|| panic!("missing field '{field}'"))
        .value
    {
        Value::Bool(value) => *value,
        other => panic!("{field} is not Bool: {other:?}"),
    }
}

fn lineage(tracer: &Tracer, agent: &str) -> Vec<(String, u64, Option<String>)> {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentStarted" && v["agent"] == agent)
        .map(|(_, v)| {
            (
                v["instance_id"]
                    .as_str()
                    .expect("AgentStarted carries its instance_id")
                    .to_string(),
                v["attempt"]
                    .as_u64()
                    .expect("AgentStarted carries its attempt"),
                v["previous_instance_id"].as_str().map(str::to_string),
            )
        })
        .collect()
}

fn crash_restart_source() -> &'static str {
    r#"
event Ready
  name: Text

event Work
  n: Number

agent worker
  subscribe Work
  on start
    emit Ready(name: "worker")
  on Work(n: Number)
    say "working"

warden boss
  manages [worker]
  on crash: restart, self
"#
}

#[tokio::test]
async fn crash_restart_publishes_one_event_matching_trace_and_lineage() {
    let tracer = Tracer::with_capture();
    let program = parse_program(crash_restart_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "test-ready").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "outside").await;
    runtime.spawn_all().await.expect("agent spawns");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    recv_event(&mut ready_rx).await;
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();

    let event = recv_event(&mut restarted_rx).await;
    // AgentStarted is traced when the replacement task first runs, after the
    // restart event is published: wait for its Ready before stopping.
    recv_event(&mut ready_rx).await;
    signals.send(AgentSignal::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor join")
        .expect("supervisor returned an error");
    assert!(
        drain_events(&mut restarted_rx).is_empty(),
        "exactly one WardenRestarted for one replacement"
    );

    assert_schema(&event, "WardenRestarted");
    assert_eq!(event.source_agent, "warden:boss");

    let action = tracer
        .captured_log()
        .into_iter()
        .find(|(name, value)| name == "ward_action" && value["failure_type"] == "Crash")
        .expect("one crash ward_action");
    let (_, action) = action;
    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 2, "one replacement: {lineage:?}");
    assert_eq!(
        text(&event, "warden_name"),
        action["warden"].as_str().unwrap()
    );
    assert_eq!(
        text(&event, "agent_name"),
        action["agent"].as_str().unwrap()
    );
    assert_eq!(text(&event, "instance_id"), lineage[1].0);
    assert_eq!(text(&event, "previous_instance_id"), lineage[0].0);
    assert_eq!(
        text(&event, "previous_instance_id"),
        action["instance_id"].as_str().unwrap()
    );
    assert_eq!(number(&event, "attempt"), 2.0);
    assert_eq!(number(&event, "attempt"), lineage[1].1 as f64);
    assert_eq!(text(&event, "cause"), "crash");
    assert_eq!(
        text(&event, "cause"),
        action["failure_type"].as_str().unwrap().to_lowercase()
    );
    assert_eq!(number(&event, "retry_count"), 1.0);
    assert_eq!(
        number(&event, "retry_count"),
        action["retry_count"].as_f64().unwrap()
    );
}

fn scope_all_source() -> &'static str {
    r#"
event Ready
  name: Text

event Observed
  agent_name: Text
  cause: Text
  retry_count: Number
  instance_id: Text
  attempt: Number

event Idle
  n: Number

agent crasher
  subscribe Idle
  on start
    emit Ready(name: "crasher")
  on Idle(n: Number)
    say "crasher"

agent subscriber
  subscribe WardenRestarted
  on start
    emit Ready(name: "subscriber")
  on WardenRestarted(warden_name: Text, agent_name: Text, instance_id: Text, previous_instance_id: Text, attempt: Number, cause: Text, retry_count: Number)
    emit Observed(agent_name: agent_name, cause: cause, retry_count: retry_count, instance_id: instance_id, attempt: attempt)

agent zeta
  subscribe Idle
  on start
    emit Ready(name: "zeta")
  on Idle(n: Number)
    say "zeta"

warden boss
  manages [crasher, subscriber, zeta]
  on crash: restart, all
"#
}

#[tokio::test]
async fn scope_all_restarted_subscriber_receives_sorted_sibling_events() {
    let tracer = Tracer::with_capture();
    let program = parse_program(scope_all_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "outside").await;
    let mut observed_rx = subscribe(&bus, "Observed", "outside-observed").await;
    runtime.spawn_all().await.expect("agents spawn");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    for _ in 0..3 {
        recv_event(&mut ready_rx).await;
    }
    signals
        .send(AgentSignal::Crash {
            agent_name: "crasher".to_string(),
        })
        .await
        .unwrap();

    let mut observed = Vec::new();
    for _ in 0..3 {
        observed.push(recv_event(&mut observed_rx).await);
    }
    // Every replacement traces AgentStarted before its start handler emits
    // Ready; wait for all three before stopping and checking lineage.
    for _ in 0..3 {
        recv_event(&mut ready_rx).await;
    }
    signals.send(AgentSignal::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor join")
        .expect("supervisor returned an error");

    let restarted = drain_events(&mut restarted_rx);
    assert_eq!(
        restarted.len(),
        3,
        "one event per replacement: {restarted:?}"
    );
    let names: Vec<String> = restarted.iter().map(|e| text(e, "agent_name")).collect();
    assert_eq!(names, vec!["crasher", "subscriber", "zeta"]);
    let causes: Vec<String> = restarted.iter().map(|e| text(e, "cause")).collect();
    assert_eq!(causes, vec!["crash", "scope", "scope"]);
    let retries: Vec<f64> = restarted.iter().map(|e| number(e, "retry_count")).collect();
    assert_eq!(retries, vec![1.0, 0.0, 0.0]);
    for event in &restarted {
        assert_schema(event, "WardenRestarted");
    }

    let observed_names: Vec<String> = observed.iter().map(|e| text(e, "agent_name")).collect();
    assert_eq!(
        observed_names,
        vec!["crasher", "subscriber", "zeta"],
        "the restarted subscriber itself received every event, in order"
    );

    for agent in ["crasher", "subscriber", "zeta"] {
        let lin = lineage(&tracer, agent);
        assert_eq!(lin.len(), 2, "{agent}: one replacement: {lin:?}");
        let event = restarted
            .iter()
            .find(|e| text(e, "agent_name") == agent)
            .expect("event for replacement");
        assert_eq!(text(event, "instance_id"), lin[1].0);
        assert_eq!(text(event, "previous_instance_id"), lin[0].0);
        assert_eq!(number(event, "attempt"), 2.0);
        assert_eq!(text(event, "warden_name"), "boss");
    }
}

#[tokio::test]
async fn refused_spawn_publishes_nothing_and_returns_ok() {
    let tracer = Tracer::with_capture();
    let program = parse_program(crash_restart_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let owner = RunOwner::new();
    runtime.set_run_owner(owner.clone());
    let bus = runtime.event_bus().clone();
    let registry = runtime.instance_registry().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "outside").await;
    runtime.spawn_all().await.expect("initial spawn admitted");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    recv_event(&mut ready_rx).await;

    // First restart is admitted and publishes exactly one event.
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let first = recv_event(&mut restarted_rx).await;
    assert_schema(&first, "WardenRestarted");
    recv_event(&mut ready_rx).await;
    assert_eq!(lineage(&tracer, "worker").len(), 2);

    // Hold the bus write guard so the restart stops the old instance, then
    // stops before admitting its replacement. Sealing the owner makes the
    // replacement a refused spawn.
    let bus_guard = bus.write().await;
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !registry.read().await.find_by_name("worker").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old instance must leave the registry before the spawn");
    owner.seal();
    drop(bus_guard);

    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after stop")
        .expect("supervisor join");
    assert!(result.is_ok(), "a stop refusal keeps Ok(()): {result:?}");
    assert!(
        drain_events(&mut restarted_rx).is_empty(),
        "the refused spawn publishes nothing"
    );
    assert_eq!(
        lineage(&tracer, "worker").len(),
        2,
        "no further AgentStarted after the refused spawn"
    );
}

fn escalation_ladder_source() -> &'static str {
    r#"
event Ready
  name: Text

event Pong
  n: Number

event Idle
  n: Number

event Ping
  n: Number

agent worker
  subscribe Idle
  on start
    emit Ready(name: "worker")
  on Idle(n: Number)
    say "worker"

agent sibling
  subscribe Ping
  on start
    emit Ready(name: "sibling")
  on Ping(n: Number)
    emit Pong(n: n)

warden boss
  manages [worker, sibling]
  on crash: restart, self
    after 2: escalate
"#
}

#[tokio::test]
async fn escalation_after_ladder_is_nonterminal_and_rest_keeps_running() {
    let tracer = Tracer::with_capture();
    let program = parse_program(escalation_ladder_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "outside").await;
    let mut pong_rx = subscribe(&bus, "Pong", "outside-pong").await;
    runtime.spawn_all().await.expect("agents spawn");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    recv_event(&mut ready_rx).await;
    recv_event(&mut ready_rx).await;

    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    // Wait until the replacement has started before crashing it too, so its
    // traced lineage holds both the first and the replacement instance.
    recv_event(&mut ready_rx).await;
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let event = recv_event(&mut escalated_rx).await;
    assert_schema(&event, "WardenEscalated");
    assert_eq!(text(&event, "warden_name"), "boss");
    assert_eq!(text(&event, "agent_name"), "worker");
    assert_eq!(text(&event, "cause"), "crash");
    assert_eq!(number(&event, "retry_count"), 2.0);
    assert!(!boolean(&event, "terminal"));
    assert_eq!(text(&event, "instance_id"), lineage(&tracer, "worker")[1].0);
    assert_eq!(number(&event, "attempt"), 2.0);
    assert!(drain_events(&mut escalated_rx).is_empty());

    // The sibling kept running: a ping still reaches its handler.
    publish_event(
        &bus,
        "Ping",
        HashMap::from([("n".to_string(), Value::Number(1.0))]),
    )
    .await;
    let pong = recv_event(&mut pong_rx).await;
    assert_eq!(number(&pong, "n"), 1.0);

    signals.send(AgentSignal::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor join")
        .expect("supervisor returned an error");
}

#[derive(Clone, Copy)]
enum TerminalMode {
    RetryCap,
    Budget,
}

#[derive(Clone, Copy)]
enum TerminalSubscriber {
    Healthy,
    Closed,
    Full,
}

fn retry_terminal_source() -> &'static str {
    r#"
event Ready
  name: Text

event Idle
  n: Number

agent worker
  subscribe Idle
  on start
    emit Ready(name: "worker")
  on Idle(n: Number)
    say "alive"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 1 per 10s then escalate
"#
}

fn blocked_terminal_source(mode: TerminalMode) -> String {
    let retry = match mode {
        TerminalMode::RetryCap => "  max_retries 1 per 10s then escalate\n",
        TerminalMode::Budget => "",
    };
    format!(
        r#"
use
  llm.reason

event Ready
  name: Text

event Hold
  n: Number

agent worker
  subscribe Ready
  on start
    emit Ready(name: "worker")
  on Ready(name: Text)
    say "worker"

agent blocker
  subscribe Hold
  subscribe WardenEscalated
  on start
    emit Ready(name: "blocker")
  on Hold(n: Number)
    result = reason "block handler"
    say result
  on WardenEscalated(warden_name: Text, agent_name: Text, instance_id: Text, attempt: Number, cause: Text, retry_count: Number, terminal: Bool)
    say "escalated"

warden boss
  manages [worker, blocker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
{retry}"#
    )
}

struct PricedProvider {
    inner: MockProvider,
}

#[async_trait]
impl LLMProvider for PricedProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.inner.complete(request).await
    }
}

fn priced_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(PricedProvider {
            inner: MockProvider::new("mock")
                .with_default("mock response")
                .with_cost(Some(1.0), Some(1.0)),
        }),
    );
    Arc::new(registry)
}

fn exhaust_budget_tracker(tracker: &CostTracker) {
    let _ = tracker.record_usage(0, 0, 0.002);
}

fn exhausted_budget_tracker() -> CostTracker {
    let tracker = CostTracker::new(Some(0.001), 100);
    exhaust_budget_tracker(&tracker);
    tracker
}

struct GateProvider {
    inner: MockProvider,
    entered: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl LLMProvider for GateProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if request.prompt.contains("block handler") {
            let _ = self.entered.send(request.prompt.clone());
            return std::future::pending::<Result<CompletionResponse, ProviderError>>().await;
        }
        self.inner.complete(request).await
    }
}

fn gate_registry(entered: mpsc::UnboundedSender<String>) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(GateProvider {
            inner: MockProvider::new("mock")
                .with_default("mock response")
                .with_cost(Some(1.0), Some(1.0)),
            entered,
        }),
    );
    Arc::new(registry)
}

fn dummy_escalation_payload() -> EventPayload {
    EventPayload {
        event_name: "WardenEscalated".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    }
}

fn assert_same_terminal_error(expected: &RuntimeError, actual: &RuntimeError) {
    assert_eq!(
        expected.to_string(),
        actual.to_string(),
        "typed error message changed: {expected:?} vs {actual:?}"
    );
    match (expected, actual) {
        (
            RuntimeError::RetryLimitExceeded {
                warden: w1,
                agent: a1,
                retries: r1,
                window: win1,
            },
            RuntimeError::RetryLimitExceeded {
                warden: w2,
                agent: a2,
                retries: r2,
                window: win2,
            },
        ) => {
            assert_eq!(w1, w2);
            assert_eq!(a1, a2);
            assert_eq!(r1, r2);
            assert_eq!(win1, win2);
        }
        (
            RuntimeError::BudgetExceeded {
                spent: s1,
                budget: b1,
            },
            RuntimeError::BudgetExceeded {
                spent: s2,
                budget: b2,
            },
        ) => {
            assert_eq!(s1, s2);
            assert_eq!(b1, b2);
        }
        _ => panic!("unexpected terminal error pair: {expected:?} vs {actual:?}"),
    }
}

fn assert_one_terminal_event_fields(
    events: &[EventPayload],
    cause: &str,
    retry_count: f64,
    attempt: f64,
) {
    assert_eq!(events.len(), 1, "one terminal escalation: {events:?}");
    let event = &events[0];
    assert_schema(event, "WardenEscalated");
    assert_eq!(event.source_agent, "warden:boss");
    assert_eq!(text(event, "warden_name"), "boss");
    assert_eq!(text(event, "agent_name"), "worker");
    assert_eq!(text(event, "cause"), cause);
    assert_eq!(number(event, "retry_count"), retry_count);
    assert_eq!(number(event, "attempt"), attempt);
    assert!(boolean(event, "terminal"));
    assert!(!text(event, "instance_id").is_empty());
}

fn assert_one_terminal_event(events: &[EventPayload], mode: TerminalMode) {
    match mode {
        TerminalMode::RetryCap => {
            assert_one_terminal_event_fields(events, "crash", 1.0, 1.0);
        }
        TerminalMode::Budget => {
            assert_one_terminal_event_fields(events, "budget", 1.0, 1.0);
        }
    }
}

async fn run_terminal_plain(
    mode: TerminalMode,
    subscriber: Option<TerminalSubscriber>,
) -> (RuntimeError, Vec<EventPayload>) {
    let tracer = Tracer::with_capture();
    let program = parse_program(retry_terminal_source());
    let providers = match mode {
        TerminalMode::RetryCap => mock_registry(),
        TerminalMode::Budget => priced_registry(),
    };
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        providers,
        Some(tracer),
    );
    if matches!(mode, TerminalMode::Budget) {
        runtime.set_run_record(RunRecord {
            output: Arc::new(Mutex::new(Vec::new())),
            stdout_echo: false,
            cost_tracker: Some(exhausted_budget_tracker()),
        });
    }
    let bus = runtime.event_bus().clone();
    let mut healthy_rx = None;
    let mut full_rx = None;
    let mut closed_rx = None;
    match subscriber {
        None => {}
        Some(TerminalSubscriber::Healthy) => {
            healthy_rx = Some(subscribe(&bus, "WardenEscalated", "healthy").await);
        }
        Some(TerminalSubscriber::Closed) => {
            closed_rx = Some(subscribe(&bus, "WardenEscalated", "closed").await);
            healthy_rx = Some(subscribe(&bus, "WardenEscalated", "healthy").await);
        }
        Some(TerminalSubscriber::Full) => {
            full_rx = Some(subscribe(&bus, "WardenEscalated", "full").await);
            for _ in 0..64 {
                let guard = bus.read().await;
                guard.publish(&dummy_escalation_payload());
            }
            healthy_rx = Some(subscribe(&bus, "WardenEscalated", "healthy").await);
        }
    }
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    runtime.spawn_all().await.expect("agent spawns");
    // Drop the closed receiver after spawn: subscribing prunes dead senders,
    // so dropping it before spawn would remove it before the terminal publish.
    drop(closed_rx);
    let signals = runtime.signal_sender();
    recv_event(&mut ready_rx).await;
    let supervisor = tokio::spawn(async move { runtime.run().await });
    match mode {
        TerminalMode::RetryCap => {
            signals
                .send(AgentSignal::Crash {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
        }
        TerminalMode::Budget => {
            signals
                .send(AgentSignal::BudgetExceeded {
                    agent_name: "worker".to_string(),
                    detail: "injected budget".to_string(),
                })
                .await
                .unwrap();
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("terminal path must return")
        .expect("supervisor join")
        .expect_err("terminal path must return an error");
    drop(full_rx);
    let events = healthy_rx.as_mut().map(drain_events).unwrap_or_default();
    (result, events)
}

async fn run_terminal_blocked_handler(mode: TerminalMode) -> (RuntimeError, Vec<EventPayload>) {
    let tracer = Tracer::with_capture();
    let program = parse_program(&blocked_terminal_source(mode));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        gate_registry(entered_tx),
        Some(tracer),
    );
    let budget_tracker = CostTracker::new(Some(0.001), 100);
    if matches!(mode, TerminalMode::Budget) {
        runtime.set_run_record(RunRecord {
            output: Arc::new(Mutex::new(Vec::new())),
            stdout_echo: false,
            cost_tracker: Some(budget_tracker.clone()),
        });
    }
    let bus = runtime.event_bus().clone();
    let mut healthy_rx = subscribe(&bus, "WardenEscalated", "healthy").await;
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    runtime.spawn_all().await.expect("agents spawn");
    let signals = runtime.signal_sender();
    let mut ready_names = Vec::new();
    for _ in 0..2 {
        let ready = recv_event(&mut ready_rx).await;
        ready_names.push(text(&ready, "name"));
    }
    ready_names.sort();
    assert_eq!(ready_names, vec!["blocker", "worker"]);
    let supervisor = tokio::spawn(async move { runtime.run().await });

    publish_event(
        &bus,
        "Hold",
        HashMap::from([("n".to_string(), Value::Number(1.0))]),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("blocker handler must enter its blocking call")
        .expect("provider channel closed");
    if matches!(mode, TerminalMode::Budget) {
        exhaust_budget_tracker(&budget_tracker);
    }

    match mode {
        TerminalMode::RetryCap => {
            signals
                .send(AgentSignal::Crash {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
        }
        TerminalMode::Budget => {
            signals
                .send(AgentSignal::BudgetExceeded {
                    agent_name: "worker".to_string(),
                    detail: "injected budget".to_string(),
                })
                .await
                .unwrap();
        }
    }

    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("a blocked handler must not hold the terminal path")
        .expect("supervisor join")
        .expect_err("terminal path must return an error");
    (result, drain_events(&mut healthy_rx))
}

#[tokio::test]
async fn retry_cap_terminal_is_best_effort_across_subscribers() {
    let (baseline, _) = run_terminal_plain(TerminalMode::RetryCap, None).await;
    assert!(matches!(baseline, RuntimeError::RetryLimitExceeded { .. }));

    let (err, events) =
        run_terminal_plain(TerminalMode::RetryCap, Some(TerminalSubscriber::Healthy)).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event(&events, TerminalMode::RetryCap);

    for subscriber in [TerminalSubscriber::Closed, TerminalSubscriber::Full] {
        let (err, events) = run_terminal_plain(TerminalMode::RetryCap, Some(subscriber)).await;
        assert_same_terminal_error(&baseline, &err);
        assert_one_terminal_event(&events, TerminalMode::RetryCap);
    }

    let (err, events) = run_terminal_blocked_handler(TerminalMode::RetryCap).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event(&events, TerminalMode::RetryCap);
}

#[tokio::test]
async fn budget_terminal_is_best_effort_across_subscribers() {
    let (baseline, _) = run_terminal_plain(TerminalMode::Budget, None).await;
    assert!(matches!(baseline, RuntimeError::BudgetExceeded { .. }));

    let (err, events) =
        run_terminal_plain(TerminalMode::Budget, Some(TerminalSubscriber::Healthy)).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event(&events, TerminalMode::Budget);

    for subscriber in [TerminalSubscriber::Closed, TerminalSubscriber::Full] {
        let (err, events) = run_terminal_plain(TerminalMode::Budget, Some(subscriber)).await;
        assert_same_terminal_error(&baseline, &err);
        assert_one_terminal_event(&events, TerminalMode::Budget);
    }

    let (err, events) = run_terminal_blocked_handler(TerminalMode::Budget).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event(&events, TerminalMode::Budget);
}

#[tokio::test(start_paused = true)]
async fn terminal_event_waits_for_bus_reader_and_delivers_once() {
    let tracer = Tracer::with_capture();
    let program = parse_program(retry_terminal_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "outside").await;
    runtime.spawn_all().await.expect("agent spawns");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    recv_event(&mut ready_rx).await;

    let barrier = Arc::new(Barrier::new(2));
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let reader_bus = bus.clone();
    let reader_barrier = barrier.clone();
    let reader = tokio::spawn(async move {
        let guard = reader_bus.read().await;
        let _ = held_tx.send(());
        reader_barrier.wait().await;
        drop(guard);
    });
    held_rx.await.expect("reader acquired the bus read guard");

    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "ward_action" && value["response"] == "Escalate")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retry cap must trip while the reader holds the bus guard");
    barrier.wait().await;
    reader.await.expect("reader task joins");

    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("terminal path must return after the reader releases")
        .expect("supervisor join")
        .expect_err("retry cap must return an error");
    assert!(matches!(result, RuntimeError::RetryLimitExceeded { .. }));
    let events = drain_events(&mut escalated_rx);
    assert_one_terminal_event(&events, TerminalMode::RetryCap);
}

#[tokio::test(start_paused = true)]
async fn bus_guard_held_through_stop_still_returns_retry_limit_promptly() {
    let tracer = Tracer::with_capture();
    let program = parse_program(retry_terminal_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer),
    );
    runtime.set_run_owner(RunOwner::new());
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "outside").await;
    runtime.spawn_all().await.expect("agent spawns");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    recv_event(&mut ready_rx).await;

    let bus_guard = bus.write().await;
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), supervisor)
        .await
        .expect("terminal stop must not wait for the held bus guard")
        .expect("supervisor join")
        .expect_err("retry cap must return an error");
    drop(bus_guard);
    assert!(
        drain_events(&mut escalated_rx).is_empty(),
        "the expired terminal publication must deliver nothing"
    );
    assert!(matches!(result, RuntimeError::RetryLimitExceeded { .. }));
}

const SYSTEM_RETRY_TERMINAL_SOURCE: &str = r#"
event Probe
  n: Number

agent worker
  subscribe Probe
  on start
    emit Probe(n: 1)
  on Probe(n: Number)
    requires n < 0 on fail: crash
    say "alive"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 2 per 10s then escalate

system retry_system
  use
    work: worker
"#;

const SYSTEM_BUDGET_TERMINAL_SOURCE: &str = r#"
use
  llm.reason

agent worker
  on start
    result = reason "cross the budget"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system budget_system
  use
    work: worker
"#;

async fn run_system_terminal(
    mode: TerminalMode,
    with_receiver: bool,
) -> (RuntimeError, Vec<EventPayload>) {
    let src = match mode {
        TerminalMode::RetryCap => SYSTEM_RETRY_TERMINAL_SOURCE,
        TerminalMode::Budget => SYSTEM_BUDGET_TERMINAL_SOURCE,
    };
    let program = parse_program(src);
    let decl = system_decl(&program);
    let providers = match mode {
        TerminalMode::RetryCap => mock_registry(),
        TerminalMode::Budget => priced_registry(),
    };
    let tracer = Tracer::with_capture();
    let runtime =
        SystemRuntime::new(&decl, &program, providers, Some(tracer), None).expect("system builds");
    let runtime = if matches!(mode, TerminalMode::Budget) {
        runtime.with_run_record(
            Arc::new(Mutex::new(Vec::new())),
            false,
            Some(CostTracker::new(Some(0.001), 100)),
        )
    } else {
        runtime
    };
    let bus = runtime.event_bus().clone();
    let mut rx = if with_receiver {
        Some(subscribe(&bus, "WardenEscalated", "outside").await)
    } else {
        None
    };
    let err = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system terminal path must return")
        .expect_err("system terminal path must return an error");
    let events = rx.as_mut().map(drain_events).unwrap_or_default();
    (err, events)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_runtime_retry_cap_terminal_publishes_once_and_error_unchanged() {
    let (baseline, _) = run_system_terminal(TerminalMode::RetryCap, false).await;
    assert!(matches!(
        baseline,
        RuntimeError::RetryLimitExceeded { retries: 2, .. }
    ));
    let (err, events) = run_system_terminal(TerminalMode::RetryCap, true).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event_fields(&events, "crash", 2.0, 2.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_runtime_budget_terminal_publishes_once_and_error_unchanged() {
    let (baseline, _) = run_system_terminal(TerminalMode::Budget, false).await;
    assert!(matches!(baseline, RuntimeError::BudgetExceeded { .. }));
    let (err, events) = run_system_terminal(TerminalMode::Budget, true).await;
    assert_same_terminal_error(&baseline, &err);
    assert_one_terminal_event_fields(&events, "budget", 1.0, 1.0);
}

fn restart_crash_loop_source() -> &'static str {
    r#"
event Ready
  name: Text

agent worker
  subscribe WardenRestarted
  on start
    emit Ready(name: "worker")
  on WardenRestarted(warden_name: Text, agent_name: Text, instance_id: Text, previous_instance_id: Text, attempt: Number, cause: Text, retry_count: Number)
    requires retry_count < 0 on fail: crash
    say "survived"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 10s then escalate
"#
}

#[tokio::test]
async fn managed_subscriber_crashing_on_every_restart_stops_at_max_retries() {
    let tracer = Tracer::with_capture();
    let program = parse_program(restart_crash_loop_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "outside-restarted").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "outside-escalated").await;
    runtime.spawn_all().await.expect("worker spawns");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    recv_event(&mut ready_rx).await;

    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("retry cap must stop the loop")
        .expect("supervisor join")
        .expect_err("retry cap must return an error");
    match result {
        RuntimeError::RetryLimitExceeded {
            warden,
            agent,
            retries,
            window,
        } => {
            assert_eq!(warden, "boss");
            assert_eq!(agent, "worker");
            assert_eq!(retries, 3);
            assert_eq!(window, "10s");
        }
        other => panic!("expected RetryLimitExceeded, got {other:?}"),
    }

    let restarted = drain_events(&mut restarted_rx);
    assert_eq!(
        restarted.len(),
        2,
        "max_retries 3 admits two replacements before the third failure: {restarted:?}"
    );
    for (i, event) in restarted.iter().enumerate() {
        assert_schema(event, "WardenRestarted");
        assert_eq!(text(event, "cause"), "crash");
        assert_eq!(number(event, "retry_count"), (i + 1) as f64);
        assert_eq!(number(event, "attempt"), (i + 2) as f64);
    }
    let escalated = drain_events(&mut escalated_rx);
    assert_eq!(escalated.len(), 1, "one terminal escalation: {escalated:?}");
    assert_schema(&escalated[0], "WardenEscalated");
    assert_eq!(number(&escalated[0], "retry_count"), 3.0);
    assert!(boolean(&escalated[0], "terminal"));
}

fn release_adopt_source() -> &'static str {
    r#"
event Ready
  name: Text

event Idle
  n: Number

agent worker
  subscribe Idle
  on start
    emit Ready(name: "worker")
  on Idle(n: Number)
    say "worker"

warden boss
  manages [worker]
  on crash: escalate, self
"#
}

#[tokio::test]
async fn release_then_adopt_then_escalate_keeps_every_typed_field() {
    let tracer = Tracer::with_capture();
    let program = parse_program(release_adopt_source());
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    let bus = runtime.event_bus().clone();
    let mut ready_rx = subscribe(&bus, "Ready", "ready").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "outside").await;
    runtime.spawn_all().await.expect("worker spawns");
    recv_event(&mut ready_rx).await;

    runtime.release("worker");
    runtime.adopt(
        "worker",
        AgentBlueprint {
            decl: agent_decl(&program, "worker"),
            states: None,
            program: program.clone(),
            registry: mock_registry(),
            tracer: Some(tracer),
            skill_executor: None,
            source: None,
        },
    );
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return")
        .expect("supervisor join");
    assert!(result.is_ok(), "escalation continues cleanly: {result:?}");

    let event = recv_event(&mut escalated_rx).await;
    assert_schema(&event, "WardenEscalated");
    assert_eq!(text(&event, "warden_name"), "boss");
    assert_eq!(text(&event, "agent_name"), "worker");
    assert_eq!(text(&event, "instance_id"), "");
    assert_eq!(number(&event, "attempt"), 0.0);
    assert_eq!(text(&event, "cause"), "crash");
    assert_eq!(number(&event, "retry_count"), 1.0);
    assert!(!boolean(&event, "terminal"));
    assert!(drain_events(&mut escalated_rx).is_empty());
}

const WIRED_SYSTEM_SOURCE: &str = r#"
event Kick
  n: Number

event Observed
  agent_name: Text
  cause: Text
  retry_count: Number

agent worker
  subscribe Kick
  on start
    emit Kick(n: 1)
  on Kick(n: Number)
    requires n < 0 on fail: crash
    say "alive"

agent observer
  subscribe WardenRestarted
  subscribe WardenEscalated
  on WardenRestarted(warden_name: Text, agent_name: Text, instance_id: Text, previous_instance_id: Text, attempt: Number, cause: Text, retry_count: Number)
    emit Observed(agent_name: agent_name, cause: cause, retry_count: retry_count)
  on WardenEscalated(warden_name: Text, agent_name: Text, instance_id: Text, attempt: Number, cause: Text, retry_count: Number, terminal: Bool)
    retire

warden boss
  manages [worker]
  on crash: restart, self
    after 2: escalate
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system wired
  use
    a: worker
    b: observer
  a >> b
"#;

#[tokio::test]
async fn system_wiring_delivers_warden_events_once() {
    let program = parse_program(WIRED_SYSTEM_SOURCE);
    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(&decl, &program, mock_registry(), Some(tracer), None)
        .expect("system builds");
    let bus = runtime.event_bus().clone();
    let mut observed_rx = subscribe(&bus, "Observed", "outside-observed").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "outside-restarted").await;
    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("wired system must terminate")
        .expect("wired system completes");

    let observed = drain_events(&mut observed_rx);
    assert_eq!(
        observed.len(),
        1,
        "wiring a >> b must not duplicate the event to b: {observed:?}"
    );
    assert_eq!(text(&observed[0], "agent_name"), "worker");
    assert_eq!(text(&observed[0], "cause"), "crash");
    assert_eq!(number(&observed[0], "retry_count"), 1.0);
    let restarted = drain_events(&mut restarted_rx);
    assert_eq!(restarted.len(), 1, "one replacement event: {restarted:?}");
}

const FULL_HANDLER_SOURCE: &str = r#"
event Kick
  n: Number

agent worker
  subscribe Kick
  on start
    emit Kick(n: 1)
  on Kick(n: Number)
    requires n < 0 on fail: crash
    say "alive"

agent observer
  subscribe WardenRestarted
  subscribe WardenEscalated
  on WardenRestarted(warden_name: Text, agent_name: Text, instance_id: Text, previous_instance_id: Text, attempt: Number, cause: Text, retry_count: Number)
    say "restarted|{warden_name}|{agent_name}|{instance_id}|{previous_instance_id}|{attempt}|{cause}|{retry_count}"
  on WardenEscalated(warden_name: Text, agent_name: Text, instance_id: Text, attempt: Number, cause: Text, retry_count: Number, terminal: Bool)
    say "escalated|{warden_name}|{agent_name}|{instance_id}|{attempt}|{cause}|{retry_count}|{terminal}"
    retire

warden boss
  manages [worker]
  on crash: restart, self
    after 2: escalate
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system full_program
  use
    work: worker
    obs: observer
"#;

#[tokio::test]
async fn forge_source_handlers_read_every_field_of_both_events() {
    let program = parse_program(FULL_HANDLER_SOURCE);
    let errors: Vec<_> = forge::checker::check_all(&program, "warden_events.forge")
        .into_iter()
        .filter(|d| d.kind == DiagnosticKind::Error)
        .collect();
    assert!(errors.is_empty(), "source must check cleanly: {errors:?}");

    let decl = system_decl(&program);
    let tracer = Tracer::with_capture();
    let output = Arc::new(Mutex::new(Vec::new()));
    let runtime = SystemRuntime::new(&decl, &program, mock_registry(), Some(tracer.clone()), None)
        .expect("system builds")
        .with_run_record(output.clone(), false, None);
    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("source system must terminate")
        .expect("source system completes");

    let lines = output.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "one line per event: {lines:?}");
    let restarted: Vec<&str> = lines[0].split('|').collect();
    assert_eq!(
        restarted.len(),
        8,
        "handler read every WardenRestarted field: {restarted:?}"
    );
    assert_eq!(&restarted[..2], ["restarted", "boss"]);
    assert_eq!(restarted[2], "worker");
    assert_eq!(restarted[3].matches('-').count(), 4, "replacement uuid");
    assert_eq!(restarted[4].matches('-').count(), 4, "previous uuid");
    assert_eq!(&restarted[5..], ["2", "crash", "1"]);
    let lin = lineage(&tracer, "worker");
    assert_eq!(restarted[3], lin[1].0);
    assert_eq!(restarted[4], lin[0].0);

    let escalated: Vec<&str> = lines[1].split('|').collect();
    assert_eq!(
        escalated.len(),
        8,
        "handler read every WardenEscalated field: {escalated:?}"
    );
    assert_eq!(&escalated[..2], ["escalated", "boss"]);
    assert_eq!(escalated[2], "worker");
    assert_eq!(escalated[3], lin[1].0);
    assert_eq!(&escalated[4..], ["2", "crash", "2", "false"]);
}

// ── Issue #692: recovery completes before warden events ─────────────────────

struct RecoveryGateProvider {
    inner: MockProvider,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    open: tokio::sync::watch::Receiver<bool>,
    fail: bool,
}

#[async_trait]
impl LLMProvider for RecoveryGateProvider {
    fn name(&self) -> &str {
        "gated"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let mut open = self.open.clone();
        let _ = open.wait_for(|value| *value).await;
        if self.fail {
            Err(ProviderError::Unavailable {
                provider: "gated".to_string(),
                reason: "gated failure".to_string(),
            })
        } else {
            self.inner.complete(request).await
        }
    }
}

fn recovery_gate(
    fail: bool,
) -> (
    Arc<ProviderRegistry>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::watch::Sender<bool>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (open_tx, open_rx) = tokio::sync::watch::channel(false);
    let provider = RecoveryGateProvider {
        inner: MockProvider::new("gated").with_default("recovered"),
        entered: Mutex::new(Some(entered_tx)),
        open: open_rx,
        fail,
    };
    let mut registry = ProviderRegistry::new("gated");
    registry.register("gated", Arc::new(provider));
    (Arc::new(registry), entered_rx, open_tx)
}

async fn seed_recovery_stuck(
    registry: &forge::runtime::instance_registry::SharedInstanceRegistry,
    confidence: f32,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let context = loop {
        if let Some(context) = registry
            .try_read()
            .ok()
            .and_then(|registry| registry.find_by_name("worker").first().cloned())
            .and_then(|instance| instance.context)
        {
            break context;
        }
        assert!(Instant::now() < deadline, "worker context registered");
        tokio::task::yield_now().await;
    };
    let mut ctx = context.lock().unwrap();
    for _ in 0..6 {
        ctx.stuck_detector.record_turn(TurnRecord {
            response_text: "same".to_string(),
            confidence: Some(confidence),
            memory_hash: 9,
            input_hash: 9,
        });
    }
}

const RECOVERY_EVENT_SOURCE: &str = r#"
event Trigger
  n: Number

event Recovered
  count: Number

agent worker
  memory
    count: Number
  subscribe Trigger
  on Trigger(n: Number)
    say "working"
  if stuck
    result = reason "recover"
    memory.count = memory.count + 1
    emit Recovered(count: memory.count)
    say result

warden boss
  manages [worker]
  on stuck: restart, self
  on crash: escalate, self
"#;

/// A successful supervised recovery body's event is delivered before the
/// warden's `WardenRestarted` is published with cause stuck.
#[tokio::test]
async fn recovery_body_event_precedes_warden_restarted() {
    let program = parse_program(RECOVERY_EVENT_SOURCE);
    let tracer = Tracer::with_capture();
    let (registry, entered_rx, open_tx) = recovery_gate(false);
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        registry,
        Some(tracer),
    );
    let bus = runtime.event_bus().clone();
    let mut recovered_rx = subscribe(&bus, "Recovered", "recovered").await;
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "restarted").await;
    runtime.spawn_all().await.expect("agent spawns");
    seed_recovery_stuck(runtime.instance_registry(), 0.9).await;
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    publish_event(&bus, "Trigger", HashMap::new()).await;
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("recovery body never reached the gate")
        .unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        restarted_rx.try_recv().is_err(),
        "WardenRestarted was published before the recovery body completed"
    );
    open_tx.send(true).unwrap();

    let recovered = recv_event(&mut recovered_rx).await;
    assert_eq!(recovered.event_name, "Recovered");
    let restarted = recv_event(&mut restarted_rx).await;
    assert_schema(&restarted, "WardenRestarted");
    assert_eq!(text(&restarted, "warden_name"), "boss");
    assert_eq!(text(&restarted, "agent_name"), "worker");
    assert_eq!(text(&restarted, "cause"), "stuck");
    assert_eq!(number(&restarted, "attempt"), 2.0);
    assert_eq!(number(&restarted, "retry_count"), 1.0);

    let _ = signals.send(AgentSignal::Shutdown).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), supervisor).await;
}

/// Retiring in the supervised recovery body publishes no warden event.
#[tokio::test]
async fn recovery_retire_publishes_no_warden_event() {
    let program = parse_program(
        r#"
event Trigger
  n: Number

agent worker
  subscribe Trigger
  on Trigger(n: Number)
    say "working"
  if stuck
    retire

warden boss
  manages [worker]
  on stuck: restart, self
  on crash: escalate, self
"#,
    );
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        mock_registry(),
        Some(tracer),
    );
    let bus = runtime.event_bus().clone();
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "restarted").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "escalated").await;
    runtime.spawn_all().await.expect("agent spawns");
    seed_recovery_stuck(runtime.instance_registry(), 0.9).await;
    let supervisor = tokio::spawn(async move { runtime.run().await });
    publish_event(&bus, "Trigger", HashMap::new()).await;
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("retire did not end supervision")
        .expect("supervisor join");
    assert!(result.is_ok(), "retire returned error: {result:?}");
    assert!(
        restarted_rx.try_recv().is_err(),
        "retire published WardenRestarted"
    );
    assert!(
        escalated_rx.try_recv().is_err(),
        "retire published WardenEscalated"
    );
}

/// A failed recovery with hallucination detected publishes one stuck-caused
/// escalation and no hallucination or crash event.
#[tokio::test]
async fn failed_recovery_with_hallucination_publishes_one_stuck_escalation() {
    let program = parse_program(
        r#"
event Trigger
  n: Number

agent worker
  subscribe Trigger
  on Trigger(n: Number)
    say "working"
  if stuck
    result = reason "recover"
    say result

warden boss
  manages [worker]
  on stuck: escalate, self
  on crash: escalate, self
  on hallucination: escalate, self
"#,
    );
    let tracer = Tracer::with_capture();
    let (registry, entered_rx, open_tx) = recovery_gate(true);
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        registry,
        Some(tracer),
    );
    let bus = runtime.event_bus().clone();
    let mut restarted_rx = subscribe(&bus, "WardenRestarted", "restarted").await;
    let mut escalated_rx = subscribe(&bus, "WardenEscalated", "escalated").await;
    runtime.spawn_all().await.expect("agent spawns");
    seed_recovery_stuck(runtime.instance_registry(), 0.1).await;
    let supervisor = tokio::spawn(async move { runtime.run().await });
    publish_event(&bus, "Trigger", HashMap::new()).await;
    let entered = tokio::time::timeout(Duration::from_secs(5), entered_rx).await;
    assert!(
        entered.is_ok() && entered.unwrap().is_ok(),
        "the recovery body never reached the gate"
    );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        escalated_rx.try_recv().is_err(),
        "the warden escalated before the recovery body failed"
    );
    open_tx.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("recovery escalation did not end supervision")
        .expect("supervisor join");
    assert!(result.is_ok(), "escalation returned error: {result:?}");
    assert!(
        restarted_rx.try_recv().is_err(),
        "failed recovery restarted"
    );
    let escalated = recv_event(&mut escalated_rx).await;
    assert_schema(&escalated, "WardenEscalated");
    assert_eq!(text(&escalated, "cause"), "stuck");
    assert_eq!(number(&escalated, "retry_count"), 1.0);
    assert!(!boolean(&escalated, "terminal"));
    assert!(
        drain_events(&mut escalated_rx).is_empty(),
        "failed recovery published more than one warden event"
    );
}
