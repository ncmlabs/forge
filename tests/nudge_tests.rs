// #594: an agent is stuck only when it repeats itself on the same input,
// and `nudge` is a hint, not a restart.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{Program, TopLevel};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::AgentSignal;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::warded::WardedRuntime;
use forge::tracer::Tracer;

const NUDGE_LINE: &str =
    "[nudge] Your recent turns repeated the same input and answer; try a different way.";

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn warden_decl(program: &Program, name: &str) -> forge::ast::WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .expect("source must declare the warden")
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(MockProvider::new("mock")));
    Arc::new(registry)
}

fn low_confidence_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(
            MockProvider::new("mock")
                .with_default("same answer")
                .with_confidence(Some(0.1)),
        ),
    );
    Arc::new(registry)
}

/// Records every prompt it receives, then answers like the mock provider.
struct RecordingProvider {
    inner: MockProvider,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl LLMProvider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.prompts.lock().unwrap().push(request.prompt.clone());
        self.inner.complete(request).await
    }
}

fn recording_registry() -> (Arc<ProviderRegistry>, Arc<Mutex<Vec<String>>>) {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let provider = RecordingProvider {
        inner: MockProvider::new("recording").with_default("the same answer"),
        prompts: prompts.clone(),
    };
    let mut registry = ProviderRegistry::new("recording");
    registry.register("recording", Arc::new(provider));
    (Arc::new(registry), prompts)
}

async fn publish(bus: &SharedEventBus, event_name: &str, n: Option<f64>) {
    let mut fields = HashMap::new();
    if let Some(n) = n {
        fields.insert(
            "n".to_string(),
            ConfidentValue::deterministic(Value::Number(n)),
        );
    }
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    });
}

fn completed(tracer: &Tracer, handler: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "HandlerCompleted"
                && v["handler"].as_str() == Some(handler)
                && v["status"].as_str() == Some("success")
        })
        .count()
}

fn ward_actions(tracer: &Tracer, failure_type: &str, response: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "ward_action"
                && v["failure_type"].as_str() == Some(failure_type)
                && v["response"].as_str() == Some(response)
        })
        .count()
}

fn started_count(tracer: &Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentStarted" && v["agent"].as_str() == Some(agent))
        .count()
}

fn ward_action_count(tracer: &Tracer, failure_type: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "ward_action" && v["failure_type"].as_str() == Some(failure_type)
        })
        .count()
}

fn stale_dropped(tracer: &Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "stale_signal_dropped"
                && v["agent"].as_str() == Some(agent)
                && v["signal"].as_str() == Some("stuck")
        })
        .count()
}

async fn wait_for<F>(tracer: &Tracer, mut check: F, what: &str)
where
    F: FnMut(&Tracer) -> bool,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if check(tracer) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}: {:?}", tracer.captured_log());
}

async fn spawn_with_bus(
    src: &str,
    registry: Arc<ProviderRegistry>,
) -> (
    Tracer,
    SharedEventBus,
    forge::runtime::instance_registry::SharedInstanceRegistry,
    tokio::sync::mpsc::Sender<AgentSignal>,
    tokio::task::JoinHandle<()>,
) {
    let program = parse_program(src);
    let decl = warden_decl(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(decl, &program, registry, Some(tracer.clone()));
    runtime.spawn_all().await.expect("agents spawn");
    let bus = runtime.event_bus().clone();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let handle = tokio::spawn(async move { runtime.run().await.expect("supervisor returns ok") });
    (tracer, bus, registry, signals, handle)
}

async fn await_supervisor(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor did not return")
        .expect("supervisor task join");
}

/// Ten different events, alike answers, no memory writes: not stuck, and a
/// shutdown event published afterwards still reaches the same instance.
#[tokio::test]
async fn ten_different_events_without_memory_writes_are_not_stuck() {
    let mut src = String::from("event Shutdown\n  n: Number\n\nagent worker\n");
    for i in 0..10 {
        src.push_str(&format!("  subscribe E{i}\n"));
    }
    src.push_str("  subscribe Shutdown\n  on start\n    say \"ready\"\n");
    for i in 0..10 {
        src.push_str(&format!(
            "  on E{i}(n: Number): Text\n    give \"same answer\"\n"
        ));
    }
    src.push_str(
        "  on Shutdown(n: Number)\n    say \"shutdown-handled\"\n    retire\n\n\
         warden boss\n  manages [worker]\n  on stuck: nudge, self\n  on crash: restart, self\n",
    );
    let (tracer, bus, _registry, _signals, handle) = spawn_with_bus(&src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for i in 0..10 {
        publish(&bus, &format!("E{i}"), None).await;
    }
    wait_for(&tracer, |t| completed(t, "E9") >= 1, "last event handled").await;
    publish(&bus, "Shutdown", None).await;
    await_supervisor(handle).await;
    assert_eq!(
        ward_actions(&tracer, "Stuck", "Nudge"),
        0,
        "different events must not report stuck"
    );
    assert_eq!(started_count(&tracer, "worker"), 1);
    assert!(
        tracer
            .captured_log()
            .iter()
            .any(|(name, v)| name == "say" && v["text"] == "shutdown-handled"),
        "the shutdown event after ten different events must be handled"
    );
}

/// The same event with the same values, answered alike: still stuck after
/// the configured number of turns.
#[tokio::test]
async fn same_event_same_values_answered_alike_is_stuck() {
    let src = r#"
event Ping
  n: Number

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    answer = reason "answer for {n}"
    when answer.sure -> give answer
    else -> give "fallback"

warden boss
  manages [worker]
  on stuck: nudge, self
  on crash: restart, self
"#;
    let (tracer, bus, _registry, _signals, handle) = spawn_with_bus(src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "stuck nudge",
    )
    .await;
    assert_eq!(
        started_count(&tracer, "worker"),
        1,
        "nudge must not restart"
    );
    publish(&bus, "Ping", Some(1.0)).await;
    wait_for(&tracer, |t| completed(t, "Ping") >= 4, "event after nudge").await;
    let signals_bus = bus.clone();
    let _ = signals_bus;
    // End the supervisor through a fresh stuck-free window: shut down via a
    // second agent-free path is unavailable, so stop by dropping the task.
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// `nudge` on `stuck`: same instance, memory kept, the next event delivered,
/// and the hint in exactly one prompt.
#[tokio::test]
async fn nudge_keeps_instance_memory_and_hints_exactly_once() {
    let src = r#"
event Ping
  n: Number

agent worker
  memory
    count: Number
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    memory.count = memory.count + 1
    answer = reason "answer for {n}"
    when answer.sure -> give answer
    else -> give "fallback"

warden boss
  manages [worker]
  on stuck: nudge, self
  on crash: restart, self
"#;
    let (registry, prompts) = recording_registry();
    let (tracer, bus, instances, _signals, handle) = spawn_with_bus(src, registry).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "stuck nudge",
    )
    .await;
    assert_eq!(
        started_count(&tracer, "worker"),
        1,
        "nudge must keep the instance"
    );
    assert_eq!(
        ward_actions(&tracer, "Stuck", "Restart"),
        0,
        "nudge must not restart"
    );

    // The next event reaches the same instance and the hint is in its prompt.
    publish(&bus, "Ping", Some(1.0)).await;
    wait_for(&tracer, |t| completed(t, "Ping") >= 4, "event after nudge").await;
    publish(&bus, "Ping", Some(1.0)).await;
    wait_for(
        &tracer,
        |t| completed(t, "Ping") >= 5,
        "second event after nudge",
    )
    .await;

    let prompts = prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 5, "one prompt per Ping: {prompts:?}");
    for prompt in &prompts[..3] {
        assert!(
            !prompt.starts_with(NUDGE_LINE),
            "no hint before the nudge: {prompt:?}"
        );
    }
    assert!(
        prompts[3].starts_with(&format!("{NUDGE_LINE}\n")),
        "the first prompt after the nudge carries the hint: {:?}",
        prompts[3]
    );
    assert!(
        !prompts[4].starts_with(NUDGE_LINE),
        "the hint is consumed once"
    );
    assert_eq!(
        prompts.iter().filter(|p| p.contains(NUDGE_LINE)).count(),
        1,
        "the hint appears in exactly one prompt"
    );
    // History was cleared: two turns after the nudge do not re-report.
    assert_eq!(ward_actions(&tracer, "Stuck", "Nudge"), 1);

    // Memory was kept across the nudge: five increments, not a fresh start.
    let context = instances
        .read()
        .await
        .find_by_name("worker")
        .first()
        .and_then(|instance| instance.context.clone())
        .expect("worker context registered");
    let count = context
        .lock()
        .unwrap()
        .memory
        .get("count")
        .and_then(|value| match &value.value {
            Value::Number(n) => Some(*n),
            _ => None,
        });
    assert_eq!(count, Some(5.0), "memory must survive the nudge");
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// `nudge` on `crash` restarts: there is no live instance to hint.
#[tokio::test]
async fn nudge_on_crash_restarts() {
    let src = r#"
event Trigger
  n: Number

agent worker
  subscribe Trigger
  on start
    say "ready"
  on Trigger(n: Number)
    say nonexistent_var

warden boss
  manages [worker]
  on crash: nudge, self
"#;
    let (tracer, bus, _registry, _signals, handle) = spawn_with_bus(src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    publish(&bus, "Trigger", None).await;
    wait_for(
        &tracer,
        |t| ward_actions(t, "Crash", "Nudge") >= 1,
        "crash nudge",
    )
    .await;
    wait_for(
        &tracer,
        |t| started_count(t, "worker") >= 2,
        "restart after crash nudge",
    )
    .await;
    assert_eq!(started_count(&tracer, "worker"), 2);
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// Scope `all` hints the running siblings as well as the failing agent.
#[tokio::test]
async fn nudge_scope_all_hints_running_siblings() {
    let src = r#"
event Ping
  n: Number

event Other
  n: Number

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    answer = reason "worker answer for {n}"
    when answer.sure -> give answer
    else -> give "fallback"

agent sibling
  subscribe Other
  on start
    say "sibling ready"
  on Other(n: Number): Text
    answer = reason "sibling answer for {n}"
    when answer.sure -> give answer
    else -> give "fallback"

warden boss
  manages [worker, sibling]
  on stuck: nudge, all
  on crash: restart, self
"#;
    let (registry, prompts) = recording_registry();
    let (tracer, bus, _instances, _signals, handle) = spawn_with_bus(src, registry).await;
    wait_for(&tracer, |t| completed(t, "start") >= 2, "both agents start").await;
    publish(&bus, "Other", Some(1.0)).await;
    wait_for(
        &tracer,
        |t| completed(t, "Other") >= 1,
        "sibling first event",
    )
    .await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "worker stuck",
    )
    .await;
    assert_eq!(started_count(&tracer, "worker"), 1);
    assert_eq!(started_count(&tracer, "sibling"), 1);

    publish(&bus, "Ping", Some(1.0)).await;
    publish(&bus, "Other", Some(1.0)).await;
    wait_for(
        &tracer,
        |t| completed(t, "Ping") >= 4 && completed(t, "Other") >= 2,
        "events after nudge",
    )
    .await;

    let prompts = prompts.lock().unwrap().clone();
    let worker_prompts: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("worker answer"))
        .collect();
    let sibling_prompts: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("sibling answer"))
        .collect();
    assert_eq!(worker_prompts.len(), 4);
    assert_eq!(sibling_prompts.len(), 2);
    assert!(
        worker_prompts[3].starts_with(&format!("{NUDGE_LINE}\n")),
        "worker hint: {:?}",
        worker_prompts[3]
    );
    assert!(
        sibling_prompts[1].starts_with(&format!("{NUDGE_LINE}\n")),
        "sibling hinted by scope all: {:?}",
        sibling_prompts[1]
    );
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// The hint is consumed by the next `reason` — including one inside a task
/// the agent calls — and not by a `classify` call.
#[tokio::test]
async fn hint_reaches_reason_in_a_task_but_not_classify() {
    let src = r#"
event Ping
  n: Number

event Classify
  n: Number

task answer_for
  needs text: Text
  gives Text
  do
    answer = reason "answer for {text}"
    when answer.sure -> give answer
    else -> give "fallback"

agent worker
  subscribe Ping
  subscribe Classify
  on start
    say "ready"
  on Ping(n: Number): Text
    give answer_for("{n}")
  on Classify(n: Number): Text
    label = classify "some text" into ["buy", "support"]
    when label.sure -> give "sure:{label}"
    else -> give "else:{label}"

warden boss
  manages [worker]
  on stuck: nudge, self
  on crash: restart, self
"#;
    let (registry, prompts) = recording_registry();
    let (tracer, bus, _instances, _signals, handle) = spawn_with_bus(src, registry).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "stuck nudge",
    )
    .await;

    publish(&bus, "Classify", None).await;
    wait_for(
        &tracer,
        |t| completed(t, "Classify") >= 1,
        "classify handled",
    )
    .await;
    publish(&bus, "Ping", Some(1.0)).await;
    wait_for(
        &tracer,
        |t| completed(t, "Ping") >= 4,
        "ping after classify",
    )
    .await;

    let prompts = prompts.lock().unwrap().clone();
    let classify_prompt = prompts
        .iter()
        .find(|p| p.contains("Classify the following"))
        .expect("a classify prompt was sent");
    assert!(
        !classify_prompt.contains(NUDGE_LINE),
        "classify must not consume the hint: {classify_prompt:?}"
    );
    let last_reason = prompts
        .iter()
        .rfind(|p| p.contains("answer for"))
        .expect("a reason prompt was sent");
    assert!(
        last_reason.starts_with(&format!("{NUDGE_LINE}\n")),
        "the reason inside the task carries the hint: {last_reason:?}"
    );
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// Two `Stuck` reports queued before the first nudge are one episode: the
/// nudge drops the older one instead of letting `after 2: restart` fire at
/// once.
#[tokio::test]
async fn two_queued_stuck_reports_with_after_two_restart_give_one_intervention() {
    let src = r#"
event Ping
  n: Number

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    give "same answer"

warden boss
  manages [worker]
  on stuck: nudge, self
    after 2: restart
    after 3: escalate
"#;
    let (tracer, bus, instances, signals, handle) = spawn_with_bus(src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    let guard = instances.write().await;
    for _ in 0..4 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| completed(t, "Ping") >= 4,
        "two stuck dispatches",
    )
    .await;
    drop(guard);
    let _ = signals.send(AgentSignal::Shutdown).await;
    await_supervisor(handle).await;

    assert_eq!(
        ward_actions(&tracer, "Stuck", "Nudge"),
        1,
        "the queued duplicate must not add an intervention"
    );
    assert_eq!(
        ward_actions(&tracer, "Stuck", "Restart"),
        0,
        "one episode must not reach after 2: restart"
    );
    assert_eq!(started_count(&tracer, "worker"), 1);
}

/// A turn that reports both `Hallucination` and `Stuck` is one episode: the
/// first nudge drops the second signal of the same turn.
#[tokio::test]
async fn one_turn_with_hallucination_and_stuck_gives_one_intervention() {
    let src = r#"
event Ping
  n: Number

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    answer = reason "answer for {n}"
    when answer.sure -> give answer
    else -> give answer

warden boss
  manages [worker]
  on hallucination: nudge, self
  on stuck: nudge, self
"#;
    let (tracer, bus, _instances, signals, handle) =
        spawn_with_bus(src, low_confidence_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(&tracer, |t| completed(t, "Ping") >= 3, "stuck turn").await;
    let _ = signals.send(AgentSignal::Shutdown).await;
    await_supervisor(handle).await;

    assert_eq!(
        ward_action_count(&tracer, "Hallucination"),
        1,
        "the turn reports hallucination once"
    );
    assert_eq!(
        ward_action_count(&tracer, "Stuck"),
        0,
        "the stuck signal from the same turn must be dropped"
    );
    assert_eq!(
        ward_action_count(&tracer, "Hallucination") + ward_action_count(&tracer, "Stuck"),
        1,
        "one turn must produce one intervention"
    );
}

/// A signal sent after the nudge belongs to the new episode and counts as the
/// second stuck report, so `after 2: restart` restarts then.
#[tokio::test]
async fn new_episode_after_nudge_counts_as_second() {
    let src = r#"
event Ping
  n: Number

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    give "same answer"

warden boss
  manages [worker]
  on stuck: nudge, self
    after 2: restart
    after 3: escalate
"#;
    let (tracer, bus, instances, signals, handle) = spawn_with_bus(src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    let guard = instances.write().await;
    for _ in 0..4 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| completed(t, "Ping") >= 4,
        "first episode's two dispatches",
    )
    .await;
    drop(guard);
    wait_for(
        &tracer,
        |t| stale_dropped(t, "worker") >= 1 || ward_actions(t, "Stuck", "Restart") >= 1,
        "first episode settled",
    )
    .await;
    assert_eq!(
        stale_dropped(&tracer, "worker"),
        1,
        "the queued duplicate from the first episode was dropped"
    );
    assert_eq!(ward_actions(&tracer, "Stuck", "Nudge"), 1);
    assert_eq!(ward_actions(&tracer, "Stuck", "Restart"), 0);
    assert_eq!(started_count(&tracer, "worker"), 1);

    // A full new window after the nudge is the second stuck report.
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Restart") >= 1 && started_count(t, "worker") >= 2,
        "second episode restart",
    )
    .await;
    assert_eq!(ward_actions(&tracer, "Stuck", "Nudge"), 1);
    assert_eq!(ward_actions(&tracer, "Stuck", "Restart"), 1);
    let _ = signals.send(AgentSignal::Shutdown).await;
    await_supervisor(handle).await;
}

/// Scope `all` nudges the running sibling too, so the sibling's queued signal
/// from before that nudge is stale and gets no action of its own.
#[tokio::test]
async fn hinted_sibling_with_an_older_queued_signal_gets_no_action() {
    let src = r#"
event WorkerPing
  n: Number

event SiblingPing
  n: Number

agent worker
  subscribe WorkerPing
  on start
    say "worker ready"
  on WorkerPing(n: Number): Text
    give "same answer"

agent sibling
  subscribe SiblingPing
  on start
    say "sibling ready"
  on SiblingPing(n: Number): Text
    give "same answer"

warden boss
  manages [worker, sibling]
  on stuck: nudge, all
"#;
    let (tracer, bus, instances, signals, handle) = spawn_with_bus(src, mock_registry()).await;
    wait_for(&tracer, |t| completed(t, "start") >= 2, "both agents start").await;
    let guard = instances.write().await;
    for _ in 0..3 {
        publish(&bus, "WorkerPing", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "worker nudge",
    )
    .await;
    for _ in 0..3 {
        publish(&bus, "SiblingPing", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| completed(t, "SiblingPing") >= 3,
        "sibling stuck turn",
    )
    .await;
    drop(guard);
    wait_for(
        &tracer,
        |t| stale_dropped(t, "sibling") >= 1 || ward_actions(t, "Stuck", "Nudge") >= 2,
        "sibling older signal settled",
    )
    .await;
    assert_eq!(
        stale_dropped(&tracer, "sibling"),
        1,
        "the hinted sibling's older signal must be dropped"
    );
    assert_eq!(
        ward_actions(&tracer, "Stuck", "Nudge"),
        1,
        "the sibling's older signal must not call the warden again"
    );
    assert_eq!(
        tracer
            .captured_log()
            .iter()
            .filter(|(name, v)| name == "ward_action" && v["agent"].as_str() == Some("sibling"))
            .count(),
        0,
        "the sibling must receive no ward action of its own"
    );
    assert_eq!(started_count(&tracer, "worker"), 1);
    assert_eq!(started_count(&tracer, "sibling"), 1);
    let _ = signals.send(AgentSignal::Shutdown).await;
    await_supervisor(handle).await;
}

/// The hint goes to the next `reason` of the agent itself. A `reason` in a
/// pool worker does not take it, so the hint stays for the agent's next call.
#[tokio::test]
async fn reason_in_pool_worker_leaves_hint_for_agent() {
    let src = r#"
event Ping
  n: Number

task Worker
  needs text: Text
  gives Text
  do
    pool_answer = reason "pool answer for {text}"
    when pool_answer.sure -> say pool_answer
    else -> say pool_answer
    give "pool done"

pool helpers
  workers: Worker * 1
  strategy: all

agent worker
  subscribe Ping
  on start
    say "ready"
  on Ping(n: Number): Text
    pool_result = helpers.send("work", "{n}")
    say pool_result
    answer = reason "agent answer for {n}"
    when answer.sure -> give answer
    else -> give answer

warden boss
  manages [worker]
  on stuck: nudge, self
"#;
    let (registry, prompts) = recording_registry();
    let (tracer, bus, _instances, signals, handle) = spawn_with_bus(src, registry).await;
    wait_for(&tracer, |t| completed(t, "start") >= 1, "worker start").await;
    for _ in 0..3 {
        publish(&bus, "Ping", Some(1.0)).await;
    }
    wait_for(
        &tracer,
        |t| ward_actions(t, "Stuck", "Nudge") >= 1,
        "stuck nudge",
    )
    .await;
    publish(&bus, "Ping", Some(1.0)).await;
    wait_for(&tracer, |t| completed(t, "Ping") >= 4, "ping after nudge").await;
    let _ = signals.send(AgentSignal::Shutdown).await;
    await_supervisor(handle).await;

    let prompts = prompts.lock().unwrap().clone();
    let pool_prompts: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("pool answer for"))
        .collect();
    let agent_prompts: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("agent answer for"))
        .collect();
    assert_eq!(pool_prompts.len(), 4);
    assert_eq!(agent_prompts.len(), 4);
    for prompt in &pool_prompts {
        assert!(
            !prompt.contains(NUDGE_LINE),
            "a pool worker must not take the hint: {prompt:?}"
        );
    }
    assert!(
        agent_prompts[3].starts_with(&format!("{NUDGE_LINE}\n")),
        "the agent's own next reason carries the hint: {:?}",
        agent_prompts[3]
    );
    assert_eq!(
        agent_prompts
            .iter()
            .filter(|p| p.contains(NUDGE_LINE))
            .count(),
        1,
        "the pool worker left the hint for the agent exactly once"
    );
}

/// Through the real binary with the mock provider: ten different events,
/// alike answers, no memory writes — no stuck report, shutdown handled.
#[test]
fn binary_ten_different_events_are_not_stuck() {
    let mut src = String::from("event Shutdown\n  n: Number\n\nagent worker\n");
    for i in 0..10 {
        src.push_str(&format!("  subscribe E{i}\n"));
    }
    src.push_str("  subscribe Shutdown\n  on start\n");
    for i in 0..10 {
        src.push_str(&format!("    emit E{i}(n: {i})\n"));
    }
    src.push_str("    emit Shutdown(n: 0)\n");
    src.push_str("  on Shutdown(n: Number)\n    say \"shutdown-handled\"\n    retire\n");
    for i in 0..10 {
        src.push_str(&format!(
            "  on E{i}(n: Number): Text\n    give \"same answer\"\n"
        ));
    }
    src.push_str(
        "\nwarden boss\n  manages [worker]\n  on stuck: nudge, self\n  on crash: restart, self\n\n\
         system main_system\n  use\n    w: worker\n",
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("program.forge");
    std::fs::write(&program, src).expect("write program");
    // Bounded: a restart dropping the shutdown event leaves the run alive,
    // and that must fail the test rather than hang it.
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["trace", program.to_str().unwrap()])
        .env("FORGE_MOCK", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("forge binary runs");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let output = loop {
        match child.try_wait().expect("poll forge binary") {
            Some(_) => break child.wait_with_output().expect("collect forge output"),
            None => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "forge run did not finish: the shutdown event was lost"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "run failed:\n{text}");
    assert!(
        text.contains("\"shutdown-handled\"") || text.contains("shutdown-handled"),
        "shutdown event handled:\n{text}"
    );
    assert!(
        !text.contains("\"response\":\"Nudge\"") && !text.contains("\"response\": \"Nudge\""),
        "no stuck nudge for different events:\n{text}"
    );
}
