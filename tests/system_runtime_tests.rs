// FORGE system runtime tests — issue #87
// Tests for SystemRuntime: binding resolution, wiring parse, spawning,
// event routing, resource limits, and warden integration.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::SystemConfig;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::system::SystemRuntime;
use forge::tracer::Tracer;

// ── Helpers ──────────────────────────────────────────────────────────────────

fn mock_providers() -> Arc<forge::llm::registry::ProviderRegistry> {
    let config = forge::config::ForgeConfig::default_mock_config();
    Arc::new(forge::llm::registry::ProviderRegistry::from_config(config).unwrap())
}

/// Parse a complete FORGE source string and extract the system decl + full program.
fn parse_system(src: &str) -> (SystemDecl, Program) {
    let program = forge::parser::parse(src).unwrap();
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must contain a system declaration");
    (system_decl, program)
}

/// Minimal FORGE source with two agents and a system declaration.
const TWO_AGENT_SYSTEM: &str = "\
use
  llm.reason

agent my_service
  on greet(name: Text)
    result = reason \"hello {name}\"
    say result

agent my_db
  on query(q: Text)
    result = reason \"query: {q}\"
    say result

system app
  use
    svc: my_service
    db: my_db
  svc >> db
";

/// FORGE source with two agents, no wiring.
const SIMPLE_SYSTEM: &str = "\
use
  llm.reason

agent alpha
  on start()
    say \"alpha\"

agent beta
  on start()
    say \"beta\"

system pair
  use
    a: alpha
    b: beta
";

/// FORGE source with a warden managing one system agent.
const WARDEN_SYSTEM: &str = "\
use
  llm.reason

agent worker
  on start()
    say \"working\"

agent helper
  on start()
    say \"helping\"

warden supervisor
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system guarded
  use
    w: worker
    h: helper
";

// ── Binding Resolution Tests ─────────────────────────────────────────────────

#[test]
fn system_resolves_bindings_to_agents() {
    let (system_decl, program) = parse_system(TWO_AGENT_SYSTEM);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

#[test]
fn system_errors_on_unknown_agent() {
    let src = "\
use
  llm.reason

agent real_agent
  on start()
    say \"hello\"

system bad
  use
    x: nonexistent_agent
";
    let (system_decl, program) = parse_system(src);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_err());
    let err = runtime.err().unwrap().to_string();
    assert!(err.contains("nonexistent_agent"), "error: {}", err);
}

// ── Wiring Parse Tests ───────────────────────────────────────────────────────

#[test]
fn system_parses_compose_wiring() {
    let (system_decl, program) = parse_system(TWO_AGENT_SYSTEM);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

#[test]
fn system_no_wiring_is_valid() {
    let (system_decl, program) = parse_system(SIMPLE_SYSTEM);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

#[test]
fn system_three_stage_wiring() {
    let src = "\
use
  llm.reason

agent ingest
  on start()
    say \"ingest\"

agent process
  on start()
    say \"process\"

agent output
  on start()
    say \"output\"

system pipeline
  use
    i: ingest
    p: process
    o: output
  i >> p >> o
";
    let (system_decl, program) = parse_system(src);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

// ── Resource Limit Tests ─────────────────────────────────────────────────────

#[tokio::test]
async fn system_enforces_max_agents_limit() {
    let (system_decl, program) = parse_system(SIMPLE_SYSTEM);
    let providers = mock_providers();

    let config = SystemConfig {
        max_agents: Some(1),
        max_memory_mb: None,
        inbox_capacity: None,
    };

    let runtime =
        SystemRuntime::new(&system_decl, &program, providers, None, Some(&config)).unwrap();

    // Starting should fail because we have 2 agents but max is 1
    let result = runtime.start().await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("max_agents"), "error: {}", err);
}

// ── Spawning Tests ───────────────────────────────────────────────────────────

#[tokio::test]
async fn system_spawns_agents_and_exits_cleanly() {
    let (system_decl, program) = parse_system(SIMPLE_SYSTEM);
    let providers = mock_providers();

    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None).unwrap();

    let _registry = runtime.instance_registry().clone();

    // Agents will spawn and exit quickly (mock provider, no events to process)
    let result = runtime.start().await;
    assert!(result.is_ok(), "system start failed: {:?}", result);
}

const IDENTITY_SYSTEM: &str = "\
event Ping
  n: Number

agent alpha
  subscribe Ping

  on Ping(n: Number)
    say \"pong\"

system identity_check
  use
    a: alpha
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_traced_instance_id_matches_registry() {
    let (system_decl, program) = parse_system(IDENTITY_SYSTEM);
    let providers = mock_providers();
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap();
    let registry = runtime.instance_registry().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "AgentStarted" && value["agent"] == "alpha")
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let log = tracer.captured_log();
    let started = log
        .iter()
        .find(|(name, value)| name == "AgentStarted" && value["agent"] == "alpha")
        .expect("alpha AgentStarted missing");
    let traced_id = started.1["instance_id"]
        .as_str()
        .expect("AgentStarted carries instance_id")
        .to_string();
    let registered = registry.read().await.find_by_name("alpha");
    assert_eq!(registered.len(), 1, "expected one live alpha instance");
    assert_eq!(
        registered[0].instance_id.to_string(),
        traced_id,
        "registry and trace disagree on the agent instance_id"
    );

    system.abort();
}

// ── Start gate Tests (#545) ──────────────────────────────────────────────────

/// Build a system where `starter` (which emits `Kickoff` from `on start`) is
/// bound first and `worker` (the only subscriber) last, with `fillers` agents
/// in between.
fn start_gate_source(fillers: usize) -> String {
    let mut src = String::from(
        "event Kickoff\n  topic: Text\n\nagent starter\n  on start()\n    emit Kickoff(topic: \"go\")\n\n",
    );
    for i in 0..fillers {
        src.push_str(&format!(
            "agent filler_{i}\n  on start()\n    say \"filler {i}\"\n\n"
        ));
    }
    src.push_str("agent worker\n  subscribe Kickoff\n\n  on Kickoff(topic: Text)\n    say \"worker handled the kickoff\"\n\nsystem chain\n  use\n    starter: starter\n");
    for i in 0..fillers {
        src.push_str(&format!("    filler_{i}: filler_{i}\n"));
    }
    src.push_str("    worker: worker\n");
    src
}

/// A system subscribes every agent before any `on start` runs, so an earlier
/// agent's start emit reaches a later binding (#545). Multi-threaded on
/// purpose: the bug was a scheduling race, invisible on a single thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_gate_subscribes_every_agent_before_on_start() {
    const FILLERS: usize = 5;
    use forge::tracer::Tracer;

    // `worker`'s subscription keeps its bus channel open, so the system never
    // runs out of agents and `start()` cannot return on its own. Run it in the
    // background and watch the trace instead.
    for round in 0..20 {
        let src = start_gate_source(FILLERS);
        let (system_decl, program) = parse_system(&src);
        let providers = mock_providers();
        let tracer = Tracer::with_capture();

        let runtime = SystemRuntime::new(
            &system_decl,
            &program,
            providers,
            Some(tracer.clone()),
            None,
        )
        .unwrap();
        let system = tokio::spawn(async move { runtime.start().await });

        // Worker's handler is what the race swallowed. Wait for it, so the
        // assertions below read a settled trace.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !worker_handled(&tracer) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        system.abort();

        let log = tracer.captured_log();
        // The publish counts its deliveries: zero means `on start` outran the
        // subscriber's binding, which is the bug.
        let kickoff: Vec<u64> = log
            .iter()
            .filter(|(name, v)| name == "event_emit" && v["event_name"] == "Kickoff")
            .map(|(_, v)| v["subscribers"].as_u64().unwrap_or(0))
            .collect();
        assert!(
            !kickoff.is_empty() && kickoff.iter().all(|n| *n >= 1),
            "round {round}: starter's `on start` emit reached {kickoff:?} subscriber(s)"
        );
        assert!(
            worker_handled(&tracer),
            "round {round}: worker's Kickoff handler never ran"
        );
    }
}

fn worker_handled(tracer: &forge::tracer::Tracer) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, v)| name == "say" && v["text"] == "worker handled the kickoff")
}

// ── Runtime Spawn Tracking Tests (#546) ──────────────────────────────────────

/// A system agent that `spawn`s a child from its `on start`; the child's
/// `on start` reasons (slowly) and then says. Nothing in the system binds the
/// child, so only detached-spawn tracking can keep the system alive for it.
const RUNTIME_SPAWN_SYSTEM: &str = "\
use
  llm.reason

agent worker
  on start
    result = reason \"worker boot\"
    say \"worker up\"

  if stuck for 3 turns
    escalate to human

agent parent
  on start
    spawn worker as \"w\"

system boot
  use
    p: parent
";

/// Delay per call, comfortably longer than the system monitor's 50 ms exit
/// poll so a child's `reason`/`say` cannot land inside the poll window by luck.
const SLOW_MS: u64 = 150;

/// Provider whose `complete` takes `SLOW_MS` — a MockProvider returns
/// instantly, which would hide the race this test guards.
struct SlowProvider {
    name: String,
    caps: ProviderCapabilities,
}

#[async_trait::async_trait]
impl LLMProvider for SlowProvider {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }
    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        tokio::time::sleep(std::time::Duration::from_millis(SLOW_MS)).await;
        Ok(CompletionResponse {
            content: "slow response".to_string(),
            tool_calls: Vec::new(),
            tokens_in: 1,
            tokens_out: 1,
            latency_ms: SLOW_MS,
            model_used: "slow-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd: 0.0,
            confidence: forge::llm::AnswerConfidence::measured(0.85),
        })
    }
}

fn slow_providers() -> Arc<forge::llm::registry::ProviderRegistry> {
    let mut registry = forge::llm::registry::ProviderRegistry::new("slow");
    registry.register(
        "slow",
        Arc::new(SlowProvider {
            name: "slow".to_string(),
            caps: ProviderCapabilities::default(),
        }),
    );
    Arc::new(registry)
}

/// #546: a `system` run must wait for agents spawned at runtime. The child here
/// outlives the parent by `SLOW_MS`, so without the wait it is torn down mid-call
/// and `worker up` never reaches the output. 20 runs: this must hold every time.
#[tokio::test]
async fn system_waits_for_agents_spawned_at_runtime() {
    let (system_decl, program) = parse_system(RUNTIME_SPAWN_SYSTEM);
    let providers = slow_providers();

    for run in 0..20 {
        // Fresh tracer per run: the assertion is about *this* run's output.
        let tracer = Tracer::with_capture();
        let runtime = SystemRuntime::new(
            &system_decl,
            &program,
            providers.clone(),
            Some(tracer.clone()),
            None,
        )
        .unwrap();

        runtime.start().await.expect("system start failed");

        let log = tracer.captured_log();
        let says: Vec<&str> = log
            .iter()
            .filter(|(event, _)| event == "say")
            .filter_map(|(_, data)| data["text"].as_str())
            .collect();
        assert!(
            says.contains(&"worker up"),
            "run {}: spawned child's `say` missing from output; says={:?}",
            run,
            says
        );

        let llm_calls = log
            .iter()
            .filter(|(event, _)| event == "llm_response")
            .count();
        assert!(
            llm_calls >= 1,
            "run {}: the spawned child's reason call was not counted (0 LLM calls)",
            run
        );
    }
}

// ── Warden Integration Tests ─────────────────────────────────────────────────
#[test]
fn system_discovers_wardens_for_managed_agents() {
    let (system_decl, program) = parse_system(WARDEN_SYSTEM);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

// ── Event Routing Tests ──────────────────────────────────────────────────────

#[tokio::test]
async fn event_bus_routes_events_between_agents() {
    use forge::runtime::event_bus::{EventBus, EventPayload};

    let mut bus = EventBus::new(None);

    // Subscribe agent_b to "Foo" events
    let mut rx = bus.subscribe("Foo", "agent_b", None);

    // Add route: agent_a → agent_b
    bus.add_route("agent_a", "agent_b");

    // Publish a "Foo" event from agent_a
    let payload = EventPayload {
        event_name: "Foo".to_string(),
        args: vec![],
        source_agent: "agent_a".to_string(),
        fields: HashMap::new(),
    };

    let delivered = bus.publish(&payload);
    assert!(
        delivered >= 1,
        "expected at least 1 delivery, got {}",
        delivered
    );

    // agent_b should have received the event
    let event = rx.recv().await.unwrap();
    assert_eq!(event.event_name, "Foo");
    assert_eq!(event.source_agent, "agent_a");
}

#[tokio::test]
async fn event_bus_routing_adds_delivery_to_target() {
    use forge::runtime::event_bus::{EventBus, EventPayload};

    let mut bus = EventBus::new(None);

    // agent_b subscribes to "Foo" — it's a route target from agent_a
    let mut rx_b = bus.subscribe("Foo", "agent_b", None);
    bus.add_route("agent_a", "agent_b");

    // Publish "Foo" from agent_a — agent_b is both a subscriber and route target
    let payload = EventPayload {
        event_name: "Foo".to_string(),
        args: vec![],
        source_agent: "agent_a".to_string(),
        fields: HashMap::new(),
    };

    let delivered = bus.publish(&payload);
    // agent_b receives via normal subscription (1) + route forward (1) = 2
    assert_eq!(delivered, 2);

    // Verify agent_b received both copies
    assert!(rx_b.recv().await.is_some());
    assert!(rx_b.recv().await.is_some());
}

#[tokio::test]
async fn event_bus_routing_does_not_forward_to_non_targets() {
    use forge::runtime::event_bus::{EventBus, EventPayload};

    let mut bus = EventBus::new(None);

    // Subscribe agent_b and agent_c to "Ping"
    let mut rx_b = bus.subscribe("Ping", "agent_b", None);
    let mut rx_c = bus.subscribe("Ping", "agent_c", None);

    // Route only a → b (NOT a → c)
    bus.add_route("agent_a", "agent_b");

    let payload = EventPayload {
        event_name: "Ping".to_string(),
        args: vec![],
        source_agent: "agent_a".to_string(),
        fields: HashMap::new(),
    };

    let delivered = bus.publish(&payload);

    // agent_b receives via both normal subscription match AND routing
    assert!(rx_b.recv().await.is_some());

    // agent_c receives via normal subscription match (both subscribed to "Ping"),
    // but NOT via routing. The bus delivers to all matching subscribers.
    assert!(rx_c.recv().await.is_some());

    // Total delivered should include both subscribers + 1 route forward
    // (but forward to agent_b only counts once since it goes through same channel)
    assert!(delivered >= 2);
}

#[tokio::test]
async fn planner_post_message_route_does_not_reach_implementer() {
    use forge::runtime::event_bus::{EventBus, EventPayload};

    let mut bus = EventBus::new(None);

    let mut rx_slack = bus.subscribe("PostMessage", "slack_adapter", None);
    let mut rx_impl = bus.subscribe("ImplementationApproved", "implementer", None);

    bus.add_route("planner", "implementer");

    let payload = EventPayload {
        event_name: "PostMessage".to_string(),
        args: vec![],
        source_agent: "planner".to_string(),
        fields: HashMap::new(),
    };

    let delivered = bus.publish(&payload);

    assert_eq!(delivered, 1);
    assert_eq!(rx_slack.recv().await.unwrap().event_name, "PostMessage");
    assert!(rx_impl.try_recv().is_err());
}

// ── Config Parsing Tests ─────────────────────────────────────────────────────

#[test]
fn parse_system_config_from_toml() {
    let toml_str = r#"
[llm]
default = "mock"

[providers.mock]
type = "mock"

[system]
max_agents = 50
max_memory_mb = 512
"#;
    let config: forge::config::ForgeConfig = toml::from_str(toml_str).unwrap();
    let system = config.system.unwrap();
    assert_eq!(system.max_agents, Some(50));
    assert_eq!(system.max_memory_mb, Some(512));
}

#[test]
fn parse_system_config_optional() {
    let toml_str = r#"
[llm]
default = "mock"

[providers.mock]
type = "mock"
"#;
    let config: forge::config::ForgeConfig = toml::from_str(toml_str).unwrap();
    assert!(config.system.is_none());
}

// ── Full Parse-to-Runtime Test ───────────────────────────────────────────────

#[test]
fn parse_system_declaration_and_build_runtime() {
    let (system_decl, program) = parse_system(TWO_AGENT_SYSTEM);
    let providers = mock_providers();
    let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None);
    assert!(runtime.is_ok());
}

// ── One ordered inbox per agent (#575); retire shuts an agent down (#576) ────

/// `say` texts captured in order — the observable the ordering tests assert on.
fn says(tracer: &Tracer) -> Vec<String> {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "say")
        .filter_map(|(_, v)| v["text"].as_str().map(str::to_string))
        .collect()
}

/// True once `agent` traced `AgentShutdown` — it is traced last on the way
/// out, after any `say` the retiring handler made.
fn agent_shutdown(tracer: &Tracer, agent: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, v)| name == "AgentShutdown" && v["agent"] == agent)
}

/// Subscriptions for one event name + agent, from the bus's introspection.
async fn subscription_count(bus: &SharedEventBus, event_name: &str, agent_id: &str) -> usize {
    bus.read()
        .await
        .subscription_info()
        .iter()
        .filter(|s| s.event_name == event_name && s.agent_id == agent_id)
        .count()
}

/// Publish an event with no fields.
async fn publish_event(bus: &SharedEventBus, event_name: &str) {
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: vec![],
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

/// #575: one emitter publishes three event types in sequence; a subscriber to
/// all three must see them in publish order. Before the fix every subscription
/// got its own bus channel and its own forwarder task, so the merge order was a
/// scheduling race — the #574 spike saw 4 different outcomes in 10 runs.
const ORDERED_INBOX_SYSTEM: &str = "\
event One
  n: Number

event Two
  n: Number

event Three
  n: Number

agent driver
  on start
    emit One(n: 1)
    emit Two(n: 2)
    emit Three(n: 3)

agent sink
  subscribe One
  subscribe Two
  subscribe Three

  on One(n: Number)
    say \"One\"

  on Two(n: Number)
    say \"Two\"

  on Three(n: Number)
    say \"Three\"

system ordered
  use
    d: driver
    s: sink
";

/// 200 rounds, multi-threaded on purpose: the bug is a scheduling race,
/// invisible on a single thread and unlikely to show up in a single run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribed_agent_sees_events_in_publish_order() {
    for round in 0..200 {
        let (system_decl, program) = parse_system(ORDERED_INBOX_SYSTEM);
        let providers = mock_providers();
        let tracer = Tracer::with_capture();
        let runtime = SystemRuntime::new(
            &system_decl,
            &program,
            providers,
            Some(tracer.clone()),
            None,
        )
        .unwrap();

        // `sink` stays subscribed, so the system never runs out of agents and
        // `start()` cannot return on its own. Watch the captured says instead.
        let system = tokio::spawn(async move { runtime.start().await });
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && says(&tracer).len() < 3 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        system.abort();

        assert_eq!(
            says(&tracer),
            vec!["One", "Two", "Three"],
            "round {round}: subscriber saw events out of publish order"
        );
    }
}

/// #576 spike reproducer: a subscribed agent retires, and the system must still
/// exit. Before the fix `run()` joined forwarder tasks whose senders the bus
/// never dropped, so the run hung until `timeout 20` killed it.
const RETIRE_HANG_SYSTEM: &str = "\
event Ping
  n: Number

agent emitter
  on start
    emit Ping(n: 1)

agent listener
  subscribe Ping

  on Ping(n: Number)
    say \"got ping\"
    retire

system pingpong
  use
    l: listener
    e: emitter
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_subscriber_lets_the_system_exit() {
    let (system_decl, program) = parse_system(RETIRE_HANG_SYSTEM);
    let providers = mock_providers();
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system never exited after a subscribed agent retired (#576)");
    assert!(result.is_ok(), "system start failed: {:?}", result);

    let log = tracer.captured_log();
    assert!(
        says(&tracer).contains(&"got ping".to_string()),
        "listener never handled Ping; says={:?}",
        says(&tracer)
    );
    assert!(
        log.iter()
            .any(|(name, v)| name == "AgentShutdown" && v["agent"] == "listener"),
        "retiring agent's AgentShutdown was never traced; log={:?}",
        log.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
}

/// #576: an `emit` in the same handler as `retire` must still be published —
/// the retire path used to skip the event-sink drain, so `observer` never ran.
const EMIT_THEN_RETIRE_SYSTEM: &str = "\
event Kick
  k: Number

event Done
  n: Number

agent kicker
  on start
    emit Kick(k: 1)

agent worker
  subscribe Kick

  on Kick(k: Number)
    emit Done(n: 1)
    retire

agent observer
  subscribe Done

  on Done(n: Number)
    say \"done seen\"
    retire

system handoff
  use
    k: kicker
    w: worker
    o: observer
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_emitted_before_retire_is_published() {
    let (system_decl, program) = parse_system(EMIT_THEN_RETIRE_SYSTEM);
    let providers = mock_providers();
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap();

    // Watch the trace rather than `start()`: before the fix the lost event also
    // hung the run, and a timeout would hide which defect fired.
    let system = tokio::spawn(async move { runtime.start().await });
    // Wait for the shutdown trace, not the `say`: the observer can be between
    // its `say` and its retirement, so the say alone is not synchronization.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !agent_shutdown(&tracer, "observer") {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    system.abort();

    assert!(
        says(&tracer).contains(&"done seen".to_string()),
        "observer never ran: the event emitted before `retire` was dropped; says={:?}",
        says(&tracer)
    );
    assert!(
        agent_shutdown(&tracer, "observer"),
        "observer's AgentShutdown was never traced"
    );
}

/// #576: an agent that retires from `on start` still publishes the event it
/// emitted in that handler, and the system exits — the retiring agent is a
/// subscriber too, so its own inbox has to close for the run to finish.
const RETIRE_IN_START_SYSTEM: &str = "\
event Boot
  n: Number

agent quitter
  subscribe Boot

  on Boot(n: Number)
    say \"never\"

  on start
    emit Boot(n: 1)
    retire

agent watcher
  subscribe Boot

  on Boot(n: Number)
    say \"boot seen\"
    retire

system boot
  use
    q: quitter
    w: watcher
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_from_on_start_publishes_its_emit_and_shuts_down() {
    let (system_decl, program) = parse_system(RETIRE_IN_START_SYSTEM);
    let providers = mock_providers();
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system never exited after an agent retired from `on start` (#576)");
    assert!(result.is_ok(), "system start failed: {:?}", result);

    let log = tracer.captured_log();
    assert_eq!(
        says(&tracer),
        vec!["boot seen"],
        "the emit before `retire` in `on start` never reached the watcher"
    );
    assert!(
        log.iter().any(|(name, v)| name == "AgentShutdown"
            && v["agent"] == "quitter"
            && v["reason"] == "retire"),
        "the agent that retired from `on start` never traced AgentShutdown"
    );
}

/// #576: a subscription must not outlive an agent that retired from an **event**
/// handler. `run()` moves the inbox out of `self`, so `shutdown`'s
/// `event_inbox = None` was a no-op and `prune_closed` ran while the receiver
/// was still alive: the retired agent stayed on the bus, and the next publish
/// hit its dead channel.
const RETIRE_FROM_EVENT_HANDLER_SYSTEM: &str = "\
event Stop
  n: Number

event Done
  n: Number

agent listener
  subscribe Stop
  subscribe Done

  on Stop(n: Number)
    retire

  on Done(n: Number)
    say \"stale delivery\"

agent driver
  on start
    emit Stop(n: 1)

system handoff
  use
    l: listener
    d: driver
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_from_an_event_handler_leaves_no_stale_subscription() {
    let (system_decl, program) = parse_system(RETIRE_FROM_EVENT_HANDLER_SYSTEM);
    let providers = mock_providers();
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap();
    let bus = runtime.event_bus().clone();

    // Both agents exit once the listener retires, so `start()` returns only
    // after the retiring agent's `run()` returned and dropped its inbox.
    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system never exited after a subscribed agent retired (#576)");
    assert!(result.is_ok(), "system start failed: {:?}", result);

    // A publish after the retire must reach nobody: the bus holds no
    // subscription for the retired agent, and no delivery addresses a dead
    // channel.
    let log_len = tracer.captured_log().len();
    publish_event(&bus, "Done").await;

    let stop_subs = subscription_count(&bus, "Stop", "listener").await;
    let done_subs = subscription_count(&bus, "Done", "listener").await;
    let disconnected: Vec<String> = tracer
        .captured_log()
        .iter()
        .skip(log_len)
        .filter(|(name, v)| {
            name == "event_delivery_failed" && v["reason"] == "subscriber disconnected"
        })
        .map(|(_, v)| v["event_name"].as_str().unwrap_or_default().to_string())
        .collect();

    assert!(
        stop_subs == 0 && done_subs == 0 && disconnected.is_empty(),
        "a retired agent stayed on the bus: Stop={stop_subs} Done={done_subs}, \
         delivery failures={disconnected:?}"
    );
}

// ── Supervised wakes go through their warden (#692, #737) ────────────────────

const SUPERVISED_RETIRE_SYSTEM: &str = "\
agent worker
  on start
    retire

agent helper
  on start
    say \"helper\"

warden supervisor
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system guarded
  use
    w: worker
    h: helper
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_agent_is_refused_after_retire_while_unsupervised_is_recreated() {
    let (system_decl, program) = parse_system(SUPERVISED_RETIRE_SYSTEM);
    let providers = mock_providers();
    let mut runtime = SystemRuntime::new(&system_decl, &program, providers, None, None).unwrap();
    let lifecycle = runtime.ensure_lifecycle();

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system never exited after the supervised agent retired");
    assert!(result.is_ok(), "system start failed: {:?}", result);

    for name in ["w", "worker"] {
        let err = lifecycle.rehydrate_or_spawn(name).await.unwrap_err();
        assert!(
            matches!(
                err,
                forge::runtime::agent_lifecycle::AgentLifecycleError::RunStopped(ref n)
                    if n == "worker"
            ),
            "expected the retired supervised agent's ended warden to refuse for {name}, got {err:?}"
        );
    }

    let helper = lifecycle
        .rehydrate_or_spawn("h")
        .await
        .expect("an unsupervised agent is still recreated");
    assert!(!helper.was_already_live);
    assert_eq!(helper.agent_name, "helper");
}

const SUPERVISED_ESCALATE_SYSTEM: &str = "\
use
  llm.reason

agent worker
  on start
    result = reason \"crash\"
    say result

warden supervisor
  manages [worker]
  on crash: escalate, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system guarded
  use
    w: worker
";

struct PanicProvider {
    name: String,
    caps: ProviderCapabilities,
}

#[async_trait::async_trait]
impl LLMProvider for PanicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        panic!("provider panic for supervised escalation");
    }
}

fn panic_providers() -> Arc<forge::llm::registry::ProviderRegistry> {
    let mut registry = forge::llm::registry::ProviderRegistry::new("panicking");
    registry.register(
        "panicking",
        Arc::new(PanicProvider {
            name: "panicking".to_string(),
            caps: ProviderCapabilities::default(),
        }),
    );
    Arc::new(registry)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_agent_is_refused_after_escalation() {
    let (system_decl, program) = parse_system(SUPERVISED_ESCALATE_SYSTEM);
    let tracer = Tracer::with_capture();
    let mut runtime = SystemRuntime::new(
        &system_decl,
        &program,
        panic_providers(),
        Some(tracer.clone()),
        None,
    )
    .unwrap()
    .with_serve_lifetime();
    let lifecycle = runtime.ensure_lifecycle();
    let shutdown = runtime.shutdown_handle();
    let system = tokio::spawn(async move { runtime.start().await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tracer.captured_log().iter().any(|(name, value)| {
            name == "supervision_tree"
                && value["degraded_agents"]
                    .as_array()
                    .is_some_and(|agents| agents.iter().any(|agent| agent == "worker"))
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the warden did not escalate");

    for name in ["w", "worker"] {
        let err = lifecycle.rehydrate_or_spawn(name).await.unwrap_err();
        assert!(
            matches!(
                err,
                forge::runtime::agent_lifecycle::AgentLifecycleError::Escalated(ref n)
                    if n == "worker"
            ),
            "expected the escalated supervised agent to be refused for {name}, got {err:?}"
        );
    }
    shutdown.request_stop(tokio::time::Instant::now() + Duration::from_secs(1));
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("idle serving system must stop")
        .expect("system task join");
    assert!(result.is_ok(), "system stop failed: {:?}", result);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_through_warden_enforces_system_max_agents() {
    const SRC: &str = "\
agent worker
  on start
    retire

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on budget: nudge, all
  on timeout: restart, self

system limited
  use
    w: worker
";
    let (system_decl, program) = parse_system(SRC);
    let config = SystemConfig {
        max_agents: Some(1),
        max_memory_mb: None,
        inbox_capacity: None,
    };
    let snapshots = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let mut runtime = SystemRuntime::new(
        &system_decl,
        &program,
        mock_providers(),
        None,
        Some(&config),
    )
    .expect("system builds")
    .with_shared_warden_snapshots(snapshots.clone())
    .with_serve_lifetime();
    let registry = runtime.instance_registry().clone();
    let lifecycle = runtime.ensure_lifecycle();
    let shutdown = runtime.shutdown_handle();
    let system = tokio::spawn(async move { runtime.start().await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if snapshots
                .read()
                .await
                .iter()
                .any(|snapshot| snapshot.name == "boss" && snapshot.managed_agents.is_empty())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the warden did not go idle");

    registry.write().await.register("other", None);
    let err = lifecycle.rehydrate_or_spawn("worker").await.unwrap_err();
    assert!(
        matches!(
            err,
            forge::runtime::agent_lifecycle::AgentLifecycleError::MaxAgents(1)
        ),
        "expected the warden's max_agents refusal, got {err:?}"
    );
    assert_eq!(err.to_string(), "max_agents limit (1) reached");
    assert!(registry.read().await.find_by_name("worker").is_empty());

    shutdown.request_stop(tokio::time::Instant::now() + Duration::from_secs(1));
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("limited serving system must stop")
        .expect("system task join");
    assert!(result.is_ok(), "system stop failed: {:?}", result);
}

#[test]
fn cli_run_reports_refused_supervised_wake_on_stderr_without_tracing() {
    const SRC: &str = "\
event CheckDue
  n: Number

event Hold
  n: Number

agent worker
  schedule check
    when: every 2s
    mode: wake
    emit: CheckDue
    precision: high
  on start
    retire
  on CheckDue(n: Number)
    say \"woke\"

agent keeper
  timer wait: 8s
  subscribe Hold
  on start
    start wait
  on Hold(n: Number)
    say \"hold\"
  on wait.expired
    retire

warden supervisor
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: nudge, self
  on contradiction: escalate, self
  on budget: nudge, all
  on timeout: restart, self

system guarded
  use
    w: worker
    k: keeper
";
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("guarded.forge");
    std::fs::write(&program, SRC).expect("write program");
    let storage = dir.path().join("storage");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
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
        .output()
        .expect("run forge binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains(
            "wake for 'w' schedule 'check' failed: agent 'worker' is supervised by a warden"
        ),
        "refused wake was not reported on stderr: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("woke"),
        "a refused wake must not run its handler: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
