// FORGE warded runtime tests — issue #24
// Integration tests for agent lifecycle management: spawn, crash detection,
// restart, escalation ladder, scope enforcement, circuit breaker.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use forge::ast::*;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentProcess, AgentSignal, TurnRecord};
use forge::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::{AgentBlueprint, WardedRuntime};
use forge::runtime::warden::*;
use forge::tracer::AgentIdentity;

fn sp<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

// ── Test Helpers ────────────────────────────────────────────────────────────

/// Build a minimal agent that handles "start" by saying something.
/// No subscriptions → agent exits immediately from run() (channels close).
fn simple_agent(name: &str) -> AgentDecl {
    AgentDecl {
        exportable: false,
        name: sp(name.to_string()),
        lifecycle: None,
        memory: vec![],
        memory_persistent: false,
        knowledge: None,
        allows: Vec::new(),
        timers: vec![],
        schedules: vec![],
        correlates: vec![],
        webhooks: vec![],
        subscriptions: vec![],
        warden_override: vec![],
        handlers: vec![sp(OnHandler {
            event: sp("start".to_string()),
            params: vec![],
            payload_type: None,
            requires: vec![],
            body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
                TemplatePart::Text("running".to_string()),
            )]))))],
        })],
        stuck_policy: None,
    }
}

/// Build an agent that subscribes to "trigger" and crashes when it receives it.
/// The handler body references an undefined variable → RuntimeError::UndefinedVariable.
fn crashing_agent(name: &str) -> AgentDecl {
    AgentDecl {
        exportable: false,
        name: sp(name.to_string()),
        lifecycle: None,
        memory: vec![],
        memory_persistent: false,
        knowledge: None,
        allows: Vec::new(),
        timers: vec![],
        schedules: vec![],
        correlates: vec![],
        webhooks: vec![],
        subscriptions: vec![sp(SubscribeDecl {
            event_name: sp("trigger".to_string()),
            filter: None,
        })],
        warden_override: vec![],
        handlers: vec![sp(OnHandler {
            event: sp("trigger".to_string()),
            params: vec![],
            payload_type: None,
            requires: vec![],
            body: vec![
                // Reference undefined variable → crash
                sp(Stmt::Say(sp(Expr::Ident("nonexistent_var".to_string())))),
            ],
        })],
        stuck_policy: None,
    }
}

/// Build a warden that manages given agent names.
fn test_warden(
    name: &str,
    agent_names: Vec<&str>,
    policies: Vec<WardPolicy>,
    max_retries: Option<MaxRetries>,
) -> WardenDecl {
    WardenDecl {
        name: sp(name.to_string()),
        manages: agent_names.iter().map(|n| sp(n.to_string())).collect(),
        policies: policies.into_iter().map(sp).collect(),
        max_retries: max_retries.map(sp),
    }
}

fn mock_registry() -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new("mock"))
}

fn make_program(items: Vec<TopLevel>) -> Program {
    Program {
        boundary: None,
        items: items.into_iter().map(sp).collect(),
    }
}

fn crash_restart_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Crash),
        response: sp(WardResponse::Restart),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

/// Publish a "trigger" event on the bus to make crashing agents crash.
async fn publish_trigger(bus: &forge::runtime::event_bus::SharedEventBus) {
    let bus_guard = bus.read().await;
    bus_guard.publish(&EventPayload {
        event_name: "trigger".to_string(),
        args: vec![],
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

// ── Construction Tests ──────────────────────────────────────────────────────

#[tokio::test]
async fn constructs_blueprints_for_managed_agents() {
    let program = make_program(vec![
        TopLevel::Agent(Box::new(simple_agent("agent_a"))),
        TopLevel::Agent(Box::new(simple_agent("agent_b"))),
    ]);

    let runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["agent_a", "agent_b"],
            vec![crash_restart_policy()],
            None,
        ),
        &program,
        mock_registry(),
        None,
    );

    let names = runtime.warden.managed_names();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"agent_a"));
    assert!(names.contains(&"agent_b"));
}

#[tokio::test]
async fn spawns_agents_as_tokio_tasks() {
    let program = make_program(vec![TopLevel::Agent(Box::new(simple_agent("worker")))]);
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        None,
    );

    let result = runtime.spawn_all().await;
    assert!(result.is_ok(), "spawn_all failed: {:?}", result.err());
}

#[tokio::test]
async fn agents_exit_cleanly_when_no_events() {
    // Agents with no subscriptions exit immediately (no events to receive)
    let program = make_program(vec![TopLevel::Agent(Box::new(simple_agent("worker")))]);
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        None,
    );

    runtime.spawn_all().await.unwrap();

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runtime.run()).await;

    assert!(result.is_ok(), "runtime timed out");
    assert!(result.unwrap().is_ok(), "runtime returned error");
}

#[tokio::test]
async fn skips_unresolved_agents_gracefully() {
    // Warden manages "nonexistent" but no AgentDecl in program.
    // Checker catches this at compile time; runtime has no blueprint.
    let program = make_program(vec![]);
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["nonexistent"], vec![], None),
        &program,
        mock_registry(),
        None,
    );

    // spawn_all succeeds vacuously — no blueprints to spawn
    assert!(runtime.spawn_all().await.is_ok());
    // run() exits immediately — no agents to monitor
    assert!(runtime.run().await.is_ok());
}

// ── Live Agent Crash Detection ──────────────────────────────────────────────

#[tokio::test]
async fn detects_agent_crash_and_restarts() {
    // Agent subscribes to "trigger", crashes when it receives it.
    // Warden policy: on crash → restart, self.
    // After restart, agent is alive again (subscribed to trigger again).
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("crasher")))]);

    let warden_decl = test_warden(
        "boss",
        vec!["crasher"],
        vec![WardPolicy {
            failure_type: sp(FailureType::Crash),
            response: sp(WardResponse::Restart),
            scope: sp(WardScope::This),
            after_clauses: vec![sp(AfterClause {
                count: 2,
                response: sp(WardResponse::Escalate),
            })],
        }],
        None,
    );

    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();

    // Run the warden in a background task
    let handle = tokio::spawn(async move { runtime.run().await });

    // Give agents time to subscribe
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Trigger crash #1 — warden should restart (count=1, below threshold 2)
    publish_trigger(&bus).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Trigger crash #2 — warden should escalate (count=2, hits threshold)
    publish_trigger(&bus).await;

    // Wait for warden to finish — graceful degradation means Ok, not Err
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;

    assert!(result.is_ok(), "warden timed out");
    let inner = result.unwrap().unwrap();
    // Escalation is now graceful — agent is removed but runtime continues
    assert!(
        inner.is_ok(),
        "expected graceful degradation (Ok), got: {:?}",
        inner
    );
}

// ── Scope: self (one_for_one equivalent) ────────────────────────────────────

#[tokio::test]
async fn scope_self_only_restarts_crashed_agent() {
    // Two agents: crasher subscribes to "trigger", stable has no subscriptions.
    // Policy: on crash → restart, self.
    // Only crasher should be affected; stable exits normally.
    let program = make_program(vec![
        TopLevel::Agent(Box::new(crashing_agent("crasher"))),
        TopLevel::Agent(Box::new(simple_agent("stable"))),
    ]);

    let warden_decl = test_warden(
        "boss",
        vec!["crasher", "stable"],
        vec![WardPolicy {
            failure_type: sp(FailureType::Crash),
            response: sp(WardResponse::Restart),
            scope: sp(WardScope::This),
            after_clauses: vec![sp(AfterClause {
                count: 1,
                response: sp(WardResponse::Escalate),
            })],
        }],
        None,
    );

    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();

    let handle = tokio::spawn(async move { runtime.run().await });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Trigger crash — only crasher should restart, then escalate
    publish_trigger(&bus).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;

    assert!(result.is_ok(), "warden timed out");
    // Graceful degradation: escalation removes the agent but runtime continues
    let inner = result.unwrap().unwrap();
    assert!(
        inner.is_ok(),
        "expected graceful degradation (Ok), got: {:?}",
        inner
    );
}

// ── Scope: all (one_for_all equivalent) ─────────────────────────────────────

#[tokio::test]
async fn scope_all_restarts_entire_group() {
    // Policy: on crash → restart, all. When crasher crashes, ALL agents restart.
    let program = make_program(vec![
        TopLevel::Agent(Box::new(crashing_agent("crasher"))),
        TopLevel::Agent(Box::new(simple_agent("bystander"))),
    ]);

    let warden_decl = test_warden(
        "boss",
        vec!["crasher", "bystander"],
        vec![WardPolicy {
            failure_type: sp(FailureType::Crash),
            response: sp(WardResponse::Restart),
            scope: sp(WardScope::All),
            after_clauses: vec![sp(AfterClause {
                count: 1,
                response: sp(WardResponse::Escalate),
            })],
        }],
        None,
    );

    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();

    let handle = tokio::spawn(async move { runtime.run().await });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    publish_trigger(&bus).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;

    assert!(result.is_ok(), "warden timed out");
    // Graceful degradation: escalation removes agents but runtime continues
    let inner = result.unwrap().unwrap();
    assert!(
        inner.is_ok(),
        "expected graceful degradation (Ok), got: {:?}",
        inner
    );
}

// ── Escalation Ladder ───────────────────────────────────────────────────────

#[tokio::test]
async fn escalation_ladder_nudge_to_restart_to_escalate() {
    let warden_decl = test_warden(
        "boss",
        vec![],
        vec![WardPolicy {
            failure_type: sp(FailureType::Crash),
            response: sp(WardResponse::Nudge),
            scope: sp(WardScope::This),
            after_clauses: vec![
                sp(AfterClause {
                    count: 3,
                    response: sp(WardResponse::Restart),
                }),
                sp(AfterClause {
                    count: 5,
                    response: sp(WardResponse::Escalate),
                }),
            ],
        }],
        None,
    );

    let program = make_program(vec![]);
    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    let signal = FailureSignal {
        agent_name: "test".to_string(),
        failure_type: FailureType::Crash,
        detail: "crash".to_string(),
    };

    // Failures 1-2 → Nudge
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 1000)
            .unwrap()
            .response,
        WardResponse::Nudge
    );
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 2000)
            .unwrap()
            .response,
        WardResponse::Nudge
    );

    // Failure 3 → Restart (hits first threshold)
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 3000)
            .unwrap()
            .response,
        WardResponse::Restart
    );

    // Failure 4 → still Restart
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 4000)
            .unwrap()
            .response,
        WardResponse::Restart
    );

    // Failure 5 → Escalate (hits second threshold)
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 5000)
            .unwrap()
            .response,
        WardResponse::Escalate
    );

    // Failure 6+ → still Escalate
    assert_eq!(
        runtime
            .warden
            .handle_failure(&signal, &[], 6000)
            .unwrap()
            .response,
        WardResponse::Escalate
    );
}

// ── Circuit Breaker ─────────────────────────────────────────────────────────

#[tokio::test]
async fn circuit_breaker_trips_on_rapid_failures() {
    let warden_decl = test_warden(
        "boss",
        vec![],
        vec![crash_restart_policy()],
        Some(MaxRetries {
            count: 3,
            window: sp(Duration {
                value: 10,
                unit: DurationUnit::Seconds,
            }),
        }),
    );

    let program = make_program(vec![]);
    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    let signal = FailureSignal {
        agent_name: "agent_a".to_string(),
        failure_type: FailureType::Crash,
        detail: "crash".to_string(),
    };

    // Not tripped before any failures
    assert!(!runtime.warden.circuit_breaker_tripped(0));

    // Fire 3 crashes within window
    runtime.warden.handle_failure(&signal, &[], 1000);
    runtime.warden.handle_failure(&signal, &[], 2000);
    runtime.warden.handle_failure(&signal, &[], 3000);

    // Circuit breaker trips
    assert!(runtime.warden.circuit_breaker_tripped(4000));
}

#[tokio::test]
async fn circuit_breaker_respects_time_window() {
    let warden_decl = test_warden(
        "boss",
        vec![],
        vec![crash_restart_policy()],
        Some(MaxRetries {
            count: 3,
            window: sp(Duration {
                value: 5,
                unit: DurationUnit::Seconds,
            }),
        }),
    );

    let program = make_program(vec![]);
    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    let signal = FailureSignal {
        agent_name: "agent_a".to_string(),
        failure_type: FailureType::Crash,
        detail: "crash".to_string(),
    };

    // Failures spread over 12s (outside 5s window)
    runtime.warden.handle_failure(&signal, &[], 1000);
    runtime.warden.handle_failure(&signal, &[], 5000);
    runtime.warden.handle_failure(&signal, &[], 12000);

    // At t=13s, only the last failure is within the 5s window
    assert!(!runtime.warden.circuit_breaker_tripped(13000));
}

// ── Agent Override in Live Runtime ──────────────────────────────────────────

#[tokio::test]
async fn agent_override_takes_precedence() {
    let mut agent = simple_agent("special");
    agent.warden_override = vec![sp(WardPolicy {
        failure_type: sp(FailureType::Crash),
        response: sp(WardResponse::Escalate),
        scope: sp(WardScope::All),
        after_clauses: vec![],
    })];

    let program = make_program(vec![TopLevel::Agent(Box::new(agent.clone()))]);

    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["special"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        None,
    );

    // Warden default is Restart/This, but agent overrides to Escalate/All
    let signal = FailureSignal {
        agent_name: "special".to_string(),
        failure_type: FailureType::Crash,
        detail: "test".to_string(),
    };

    let action = runtime
        .warden
        .handle_failure(&signal, &agent.warden_override, 1000)
        .unwrap();
    assert_eq!(action.response, WardResponse::Escalate);
    assert_eq!(action.scope, WardScope::All);
}

// ── All Five Failure Types ──────────────────────────────────────────────────

#[tokio::test]
async fn all_failure_types_resolve_correctly() {
    let warden_decl = test_warden(
        "boss",
        vec![],
        vec![
            WardPolicy {
                failure_type: sp(FailureType::Stuck),
                response: sp(WardResponse::Nudge),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            },
            WardPolicy {
                failure_type: sp(FailureType::Crash),
                response: sp(WardResponse::Restart),
                scope: sp(WardScope::All),
                after_clauses: vec![],
            },
            WardPolicy {
                failure_type: sp(FailureType::Hallucination),
                response: sp(WardResponse::Replace),
                scope: sp(WardScope::Downstream),
                after_clauses: vec![],
            },
            WardPolicy {
                failure_type: sp(FailureType::Budget),
                response: sp(WardResponse::Escalate),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            },
            WardPolicy {
                failure_type: sp(FailureType::Timeout),
                response: sp(WardResponse::Restart),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            },
        ],
        None,
    );

    let program = make_program(vec![]);
    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), None);

    let cases = vec![
        (FailureType::Stuck, WardResponse::Nudge, WardScope::This),
        (FailureType::Crash, WardResponse::Restart, WardScope::All),
        (
            FailureType::Hallucination,
            WardResponse::Replace,
            WardScope::Downstream,
        ),
        (FailureType::Budget, WardResponse::Escalate, WardScope::This),
        (FailureType::Timeout, WardResponse::Restart, WardScope::This),
    ];

    for (ft, expected_resp, expected_scope) in cases {
        let signal = FailureSignal {
            agent_name: "test".to_string(),
            failure_type: ft,
            detail: "test".to_string(),
        };
        let action = runtime.warden.handle_failure(&signal, &[], 1000).unwrap();
        assert_eq!(
            action.response, expected_resp,
            "wrong response for {:?}",
            ft
        );
        assert_eq!(action.scope, expected_scope, "wrong scope for {:?}", ft);
    }
}

// ── #479: warden events in the run summary ──────────────────────────────────

/// A clean warded run emits the warden's supervision-tree snapshot but never
/// intervenes, so the run summary must report zero warden events (#479 review:
/// counting the snapshot made every warded run report `1 warden event`).
#[tokio::test]
async fn clean_warded_run_reports_zero_warden_events() {
    let program = make_program(vec![TopLevel::Agent(Box::new(simple_agent("worker")))]);
    let tracer = forge::tracer::Tracer::counting();
    let stats = tracer.stats();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer),
    );

    runtime.spawn_all().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runtime.run()).await;
    assert!(result.is_ok(), "runtime timed out");
    assert!(result.unwrap().is_ok(), "runtime returned error");

    assert_eq!(
        stats.warden_events(),
        0,
        "a warden that never intervened must not report a warden event"
    );
}

/// One crash restarted by the warden is at least one warden event.
#[tokio::test]
async fn crashing_agent_reports_a_warden_event() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("crasher")))]);
    let tracer = forge::tracer::Tracer::counting();
    let stats = tracer.stats();
    let warden_decl = test_warden(
        "boss",
        vec!["crasher"],
        vec![WardPolicy {
            failure_type: sp(FailureType::Crash),
            response: sp(WardResponse::Restart),
            scope: sp(WardScope::This),
            after_clauses: vec![sp(AfterClause {
                count: 1,
                response: sp(WardResponse::Escalate),
            })],
        }],
        None,
    );
    let mut runtime = WardedRuntime::new(warden_decl, &program, mock_registry(), Some(tracer));

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let handle = tokio::spawn(async move { runtime.run().await });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    publish_trigger(&bus).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;
    assert!(result.is_ok(), "warden timed out");
    assert!(
        stats.warden_events() >= 1,
        "the restart must be counted as a warden event"
    );
}

// ── Start gate (#545) ───────────────────────────────────────────────────────

#[tokio::test]
async fn spawn_after_the_start_gate_opened_does_not_wait() {
    // A warden restart goes through the same `spawn_one` path as the initial
    // spawn. Once the system's gate reads `true`, a fresh agent must run
    // `on start` at once instead of waiting for an open that already happened.
    let program = make_program(vec![TopLevel::Agent(Box::new(simple_agent("late")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["late"], vec![], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
    runtime.set_start_gate(gate_rx);

    runtime.spawn_all().await.unwrap();

    let said = || {
        tracer
            .captured_log()
            .iter()
            .any(|(name, v)| name == "say" && v["text"] == "running")
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !said() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        said(),
        "agent spawned under an open gate never ran `on start`"
    );
    drop(gate_tx);
}

// ── One inbox per agent: a restart re-subscribes cleanly (#576) ─────────────

/// Build an agent that subscribes to "trigger" and "ping": it crashes on
/// `trigger` (undefined variable) and says "pong" on `ping`.
fn crash_and_ping_agent(name: &str) -> AgentDecl {
    let mut decl = crashing_agent(name);
    decl.subscriptions.push(sp(SubscribeDecl {
        event_name: sp("ping".to_string()),
        filter: None,
    }));
    decl.handlers.push(sp(OnHandler {
        event: sp("ping".to_string()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
            TemplatePart::Text("pong".to_string()),
        )]))))],
    }));
    decl
}

/// Publish an event with no fields.
async fn publish_event(bus: &SharedEventBus, event_name: &str) {
    let bus_guard = bus.read().await;
    bus_guard.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: vec![],
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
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

fn agent_started_count(tracer: &forge::tracer::Tracer) -> usize {
    started_count(tracer, "crasher")
}

/// `AgentStarted` traces for one managed agent — its instance count.
fn started_count(tracer: &forge::tracer::Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentStarted" && v["agent"] == agent)
        .count()
}

fn said_pong(tracer: &forge::tracer::Tracer) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, v)| name == "say" && v["text"] == "pong")
}

/// A managed subscriber crashes once and the warden restarts it. The restart
/// must re-subscribe: the new instance still receives a post-restart event,
/// and the bus holds exactly one subscription per event — the dead instance's
/// channels are forgotten, so no publish logs `subscriber disconnected`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_subscriber_receives_events_without_stale_subscription() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crash_and_ping_agent(
        "crasher",
    )))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["crasher"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let warden = tokio::spawn(async move { runtime.run().await });

    // The first instance is live and subscribed to both events.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(subscription_count(&bus, "ping", "crasher").await, 1);

    publish_trigger(&bus).await;

    // Wait for the second AgentStarted trace — the restarted instance.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && agent_started_count(&tracer) < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        agent_started_count(&tracer) >= 2,
        "warden never restarted the crashed subscriber"
    );

    // (b) Exactly one subscription per event after the restart.
    assert_eq!(
        subscription_count(&bus, "ping", "crasher").await,
        1,
        "stale `ping` subscription left on the bus after the restart"
    );
    assert_eq!(
        subscription_count(&bus, "trigger", "crasher").await,
        1,
        "stale `trigger` subscription left on the bus after the restart"
    );

    // (a) The restarted instance still receives events published after it.
    publish_event(&bus, "ping").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !said_pong(&tracer) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        said_pong(&tracer),
        "the restarted subscriber never received the post-restart ping"
    );

    // No publish after the restart addressed a dead channel.
    let log = tracer.captured_log();
    let restart_at = log
        .iter()
        .enumerate()
        .filter(|(_, (name, v))| name == "AgentStarted" && v["agent"] == "crasher")
        .map(|(i, _)| i)
        .nth(1)
        .unwrap();
    let disconnected: Vec<&serde_json::Value> = log
        .iter()
        .skip(restart_at)
        .filter(|(name, v)| {
            name == "event_delivery_failed" && v["reason"] == "subscriber disconnected"
        })
        .map(|(_, v)| v)
        .collect();
    assert!(
        disconnected.is_empty(),
        "publishes after the restart hit a stale subscriber: {disconnected:?}"
    );

    warden.abort();
}

// ── Stopped instance receives nothing; crash cleanup (#576) ─────────────────

/// Provider that blocks its first call in a synchronous receive, so `abort()`
/// cannot cancel the agent task while it is inside the handler.
struct BlockingProvider {
    inner: MockProvider,
    blocked: AtomicBool,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl LLMProvider for BlockingProvider {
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
        if !self.blocked.swap(true, Ordering::SeqCst) {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
        }
        self.inner.complete(request).await
    }
}

fn blocking_agent(name: &str) -> AgentDecl {
    let mut decl = simple_agent(name);
    decl.subscriptions = vec![
        sp(SubscribeDecl {
            event_name: sp("block".to_string()),
            filter: None,
        }),
        sp(SubscribeDecl {
            event_name: sp("ping".to_string()),
            filter: None,
        }),
    ];
    decl.handlers = vec![
        sp(OnHandler {
            event: sp("block".to_string()),
            params: vec![],
            payload_type: None,
            requires: vec![],
            body: vec![sp(Stmt::Say(sp(Expr::Reason(ReasonExpr {
                prompt: Box::new(sp(Expr::Template(vec![sp(TemplatePart::Text(
                    "block".to_string(),
                ))]))),
                phase: None,
            }))))],
        }),
        sp(OnHandler {
            event: sp("ping".to_string()),
            params: vec![],
            payload_type: None,
            requires: vec![],
            body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
                TemplatePart::Text("pong".to_string()),
            )]))))],
        }),
    ];
    decl
}

fn said_pong_count(tracer: &forge::tracer::Tracer) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "say" && v["text"] == "pong")
        .count()
}

/// A stopped instance blocked in a synchronous call must already be off the
/// bus before the bounded wait and the replacement: an event published after
/// the replacement registers reaches only the new instance, and the bus keeps
/// one subscription per event for that agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_blocked_instance_receives_nothing_after_replacement() {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let provider = BlockingProvider {
        inner: MockProvider::new("blocking").with_default("done"),
        blocked: AtomicBool::new(false),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    };
    let mut registry = ProviderRegistry::new("blocking");
    registry.register("blocking", Arc::new(provider));

    let program = make_program(vec![TopLevel::Agent(Box::new(blocking_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["worker"],
            vec![WardPolicy {
                failure_type: sp(FailureType::Stuck),
                response: sp(WardResponse::Restart),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            }],
            None,
        ),
        &program,
        Arc::new(registry),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && subscription_count(&bus, "block", "worker").await == 0
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    publish_event(&bus, "block").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
        .await
        .expect("the agent never entered the blocking handler")
        .unwrap();

    signals
        .send(AgentSignal::Stuck {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && started_count(&tracer, "worker") < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        started_count(&tracer, "worker") >= 2,
        "the warden never replaced the blocked agent"
    );

    assert_eq!(
        subscription_count(&bus, "ping", "worker").await,
        1,
        "the stopped blocked instance kept a ping subscription beside its replacement"
    );
    assert_eq!(
        subscription_count(&bus, "block", "worker").await,
        1,
        "the stopped blocked instance kept a block subscription beside its replacement"
    );

    publish_event(&bus, "ping").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && said_pong_count(&tracer) < 1 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        said_pong_count(&tracer),
        1,
        "the replacement did not handle the post-replacement event exactly once"
    );

    // Let the old blocked call return; the stopped instance must still not
    // handle the event that was published after the replacement registered.
    let _ = release_tx.send(());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        said_pong_count(&tracer),
        1,
        "the old blocked instance handled an event after it was stopped"
    );

    warden.abort();
}

/// Provider whose call panics, killing the agent task without running its
/// orderly shutdown path.
struct PanicProvider {
    inner: MockProvider,
}

#[async_trait]
impl LLMProvider for PanicProvider {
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
        panic!("provider panic");
    }
}

fn reason_agent(name: &str, event: &str) -> AgentDecl {
    let mut decl = simple_agent(name);
    decl.subscriptions = vec![sp(SubscribeDecl {
        event_name: sp(event.to_string()),
        filter: None,
    })];
    decl.handlers = vec![sp(OnHandler {
        event: sp(event.to_string()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![sp(Stmt::Say(sp(Expr::Reason(ReasonExpr {
            prompt: Box::new(sp(Expr::Template(vec![sp(TemplatePart::Text(
                "boom".to_string(),
            ))]))),
            phase: None,
        }))))],
    })];
    decl
}

fn panic_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("panicking");
    registry.register(
        "panicking",
        Arc::new(PanicProvider {
            inner: MockProvider::new("panicking"),
        }),
    );
    Arc::new(registry)
}

/// A crashed agent's subscription and registry entry are cleaned up where the
/// crash is picked up, before the failure policy runs: escalation leaves no
/// subscription (and a later publish meets no dead channel) and no registry
/// entry; restart leaves exactly one registry entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalated_crash_leaves_no_subscription_and_no_registry_entry() {
    let program = make_program(vec![TopLevel::Agent(Box::new(reason_agent(
        "crasher", "trigger",
    )))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["crasher"],
            vec![WardPolicy {
                failure_type: sp(FailureType::Crash),
                response: sp(WardResponse::Escalate),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            }],
            None,
        ),
        &program,
        panic_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let instances = runtime.instance_registry().clone();
    let warden = tokio::spawn(async move { runtime.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && subscription_count(&bus, "trigger", "crasher").await == 0
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    publish_trigger(&bus).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), warden)
        .await
        .expect("warden timed out");
    assert!(result.unwrap().is_ok(), "escalation must stop gracefully");

    assert!(
        instances.read().await.find_by_name("crasher").is_empty(),
        "the escalated crashed instance is still in the registry"
    );
    assert_eq!(
        subscription_count(&bus, "trigger", "crasher").await,
        0,
        "the crashed instance is still on the bus"
    );

    let log_len = tracer.captured_log().len();
    publish_trigger(&bus).await;
    let failed: Vec<String> = tracer
        .captured_log()
        .iter()
        .skip(log_len)
        .filter(|(name, _)| name == "event_delivery_failed")
        .map(|(_, v)| v.to_string())
        .collect();
    assert!(
        failed.is_empty(),
        "publishing to the escalated agent's event reported delivery failures: {failed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_crash_leaves_exactly_one_registry_entry() {
    let program = make_program(vec![TopLevel::Agent(Box::new(reason_agent(
        "crasher", "trigger",
    )))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["crasher"], vec![crash_restart_policy()], None),
        &program,
        panic_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let instances = runtime.instance_registry().clone();
    let warden = tokio::spawn(async move { runtime.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && subscription_count(&bus, "trigger", "crasher").await == 0
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    publish_trigger(&bus).await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && started_count(&tracer, "crasher") < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        started_count(&tracer, "crasher") >= 2,
        "the warden never restarted the crashed agent"
    );

    assert_eq!(
        instances.read().await.find_by_name("crasher").len(),
        1,
        "crash followed by restart left more than one registry entry"
    );
    assert_eq!(
        subscription_count(&bus, "trigger", "crasher").await,
        1,
        "crash followed by restart left more than one bus subscription"
    );

    warden.abort();
}

/// A live bystander subscribed to "ping": says "pong", never crashes.
fn ping_agent(name: &str) -> AgentDecl {
    let mut decl = simple_agent(name);
    decl.subscriptions.push(sp(SubscribeDecl {
        event_name: sp("ping".to_string()),
        filter: None,
    }));
    decl.handlers.push(sp(OnHandler {
        event: sp("ping".to_string()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
            TemplatePart::Text("pong".to_string()),
        )]))))],
    }));
    decl
}

fn crash_restart_all_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Crash),
        response: sp(WardResponse::Restart),
        scope: sp(WardScope::All),
        after_clauses: vec![],
    }
}

fn stuck_escalate_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Stuck),
        response: sp(WardResponse::Escalate),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

fn stuck_restart_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Stuck),
        response: sp(WardResponse::Restart),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

fn hallucination_escalate_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Hallucination),
        response: sp(WardResponse::Escalate),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

fn hallucination_restart_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Hallucination),
        response: sp(WardResponse::Restart),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

/// True once a supervision snapshot lists `agent` as degraded. The warden
/// traces that snapshot after `stop_agent` returns, so it also means the stop
/// finished.
fn degraded(tracer: &forge::tracer::Tracer, agent: &str) -> bool {
    tracer.captured_log().iter().any(|(name, v)| {
        name == "supervision_tree"
            && v["degraded_agents"]
                .as_array()
                .is_some_and(|agents| agents.iter().any(|a| a == agent))
    })
}

/// Escalation stops an agent and spawns nothing, so no later spawn prunes its
/// subscription: `stop_agent` must forget it itself, or every later publish
/// keeps addressing the dead channel (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalated_agent_leaves_no_subscription_and_no_dead_delivery() {
    let program = make_program(vec![TopLevel::Agent(Box::new(ping_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![stuck_escalate_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    // The agent is live and subscribed before the escalation.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(subscription_count(&bus, "ping", "worker").await, 1);

    signals
        .send(AgentSignal::Stuck {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !degraded(&tracer, "worker") {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        degraded(&tracer, "worker"),
        "the warden never escalated 'worker'"
    );

    // The bus forgot the escalated agent, and a later publish meets no dead
    // channel.
    let log_len = tracer.captured_log().len();
    publish_event(&bus, "ping").await;
    let subs = subscription_count(&bus, "ping", "worker").await;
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
        subs == 0 && disconnected.is_empty(),
        "the escalated agent stayed on the bus: ping subs={subs}, \
         delivery failures={disconnected:?}"
    );

    warden.abort();
}

/// A scope-`all` restart stops and respawns every managed agent. `stop_agent`
/// only aborted the task and returned, so the replacement registered with the
/// bus before the aborted run loop had dropped its inbox: the live bystander
/// kept its old subscription beside the new one, and the next publish hit the
/// dead channel as well as the new instance (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_all_restart_leaves_one_subscription_per_event_for_a_bystander() {
    let program = make_program(vec![
        TopLevel::Agent(Box::new(crash_and_ping_agent("crasher"))),
        TopLevel::Agent(Box::new(ping_agent("bystander"))),
    ]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["crasher", "bystander"],
            vec![crash_restart_all_policy()],
            None,
        ),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let warden = tokio::spawn(async move { runtime.run().await });

    // Both first instances are live and subscribed.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(subscription_count(&bus, "trigger", "crasher").await, 1);
    assert_eq!(subscription_count(&bus, "ping", "bystander").await, 1);

    publish_trigger(&bus).await;

    // The crasher's failure restarts it and, by scope `all`, the bystander.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && (started_count(&tracer, "crasher") < 2 || started_count(&tracer, "bystander") < 2)
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        started_count(&tracer, "crasher") >= 2 && started_count(&tracer, "bystander") >= 2,
        "the scope-`all` restart never respawned both agents"
    );

    // Exactly one subscription per event per agent after the group restart.
    let crasher_subs = subscription_count(&bus, "trigger", "crasher").await;
    let bystander_subs = subscription_count(&bus, "ping", "bystander").await;

    // The restarted bystander still receives events, and no publish addresses
    // a dead channel.
    let bystander_handled_ping = || {
        tracer.captured_log().iter().any(|(name, v)| {
            name == "HandlerCompleted" && v["agent"] == "bystander" && v["handler"] == "ping"
        })
    };
    let log_len = tracer.captured_log().len();
    publish_event(&bus, "ping").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !bystander_handled_ping() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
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
        crasher_subs == 1
            && bystander_subs == 1
            && bystander_handled_ping()
            && disconnected.is_empty(),
        "the scope-`all` restart left stale subscriptions: crasher trigger={crasher_subs} \
         bystander ping={bystander_subs}, ping handled={}, delivery failures={disconnected:?}",
        bystander_handled_ping()
    );

    warden.abort();
}

// ── Same declaration, two instances: stopping one keeps the other (#576) ────

/// Two live instances of one declaration share the declaration name on the
/// bus. Escalating the supervised instance must remove only its subscriptions:
/// the other instance stays alive, subscribed, and still handles a later event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_supervised_instance_keeps_other_instance_subscribed_and_alive() {
    let program = make_program(vec![TopLevel::Agent(Box::new(ping_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![stuck_escalate_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let mut twin = AgentProcess::new(
        ping_agent("worker"),
        None,
        mock_registry(),
        Some(tracer.clone()),
        make_program(vec![]),
        None,
        None,
        None,
    )
    .with_event_bus(bus.clone())
    .await;
    let twin_handle = tokio::spawn(async move { twin.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && subscription_count(&bus, "ping", "worker").await < 2
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        subscription_count(&bus, "ping", "worker").await,
        2,
        "the supervised instance and its twin did not both subscribe"
    );

    signals
        .send(AgentSignal::Stuck {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !degraded(&tracer, "worker") {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        degraded(&tracer, "worker"),
        "the warden never escalated 'worker'"
    );

    assert_eq!(
        subscription_count(&bus, "ping", "worker").await,
        1,
        "stopping the supervised instance removed the same-declaration instance's subscription"
    );
    assert!(
        !twin_handle.is_finished(),
        "stopping the supervised instance closed the same-declaration instance's inbox"
    );

    let log_len = tracer.captured_log().len();
    publish_event(&bus, "ping").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && !tracer
            .captured_log()
            .iter()
            .skip(log_len)
            .any(|(name, v)| name == "say" && v["text"] == "pong")
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        tracer
            .captured_log()
            .iter()
            .skip(log_len)
            .any(|(name, v)| name == "say" && v["text"] == "pong"),
        "the remaining same-declaration instance did not handle the later event"
    );

    warden.abort();
    twin_handle.abort();
}

/// Build a declaration that handles `trigger` with a reason call (so a
/// panicking provider crashes only the supervised instance) and says "pong"
/// on `ping`.
fn reason_and_ping_agent(name: &str) -> AgentDecl {
    let mut decl = reason_agent(name, "trigger");
    decl.subscriptions.push(sp(SubscribeDecl {
        event_name: sp("ping".to_string()),
        filter: None,
    }));
    decl.handlers.push(sp(OnHandler {
        event: sp("ping".to_string()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
            TemplatePart::Text("pong".to_string()),
        )]))))],
    }));
    decl
}

fn mock_provider_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

/// Crashing the supervised instance must likewise leave a same-declaration
/// instance alive and subscribed: the crash cleanup forgets only the crashed
/// instance's subscriptions, not every instance sharing the declaration name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashing_supervised_instance_keeps_other_instance_subscribed_and_alive() {
    let program = make_program(vec![TopLevel::Agent(Box::new(reason_and_ping_agent(
        "worker",
    )))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["worker"],
            vec![WardPolicy {
                failure_type: sp(FailureType::Crash),
                response: sp(WardResponse::Escalate),
                scope: sp(WardScope::This),
                after_clauses: vec![],
            }],
            None,
        ),
        &program,
        panic_registry(),
        Some(tracer.clone()),
    );

    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let instances = runtime.instance_registry().clone();
    let warden = tokio::spawn(async move { runtime.run().await });

    // The twin uses the same declaration but a provider that does not panic.
    let mut twin = AgentProcess::new(
        reason_and_ping_agent("worker"),
        None,
        mock_provider_registry(),
        Some(tracer.clone()),
        make_program(vec![]),
        None,
        None,
        None,
    )
    .with_event_bus(bus.clone())
    .await;
    let twin_handle = tokio::spawn(async move { twin.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && (subscription_count(&bus, "trigger", "worker").await < 2
            || subscription_count(&bus, "ping", "worker").await < 2)
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        subscription_count(&bus, "trigger", "worker").await,
        2,
        "the supervised instance and its twin did not both subscribe"
    );

    publish_trigger(&bus).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), warden)
        .await
        .expect("warden timed out");
    assert!(result.unwrap().is_ok(), "escalation must stop gracefully");

    assert!(
        instances.read().await.find_by_name("worker").is_empty(),
        "the crashed supervised instance is still in the registry"
    );
    assert_eq!(
        subscription_count(&bus, "ping", "worker").await,
        1,
        "the crashed instance's cleanup removed its same-declaration twin's subscription"
    );
    assert!(
        !twin_handle.is_finished(),
        "the crashed instance's cleanup closed its same-declaration twin's inbox"
    );

    let log_len = tracer.captured_log().len();
    publish_event(&bus, "ping").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && !tracer
            .captured_log()
            .iter()
            .skip(log_len)
            .any(|(name, v)| name == "say" && v["text"] == "pong")
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        tracer
            .captured_log()
            .iter()
            .skip(log_len)
            .any(|(name, v)| name == "say" && v["text"] == "pong"),
        "the remaining same-declaration instance did not handle the later event"
    );

    twin_handle.abort();
}

/// A supervised agent that retires cleanly must lose its instance registry
/// entry when the monitoring loop sees the normal exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retired_agent_leaves_no_instance_registry_entry() {
    let mut decl = simple_agent("worker");
    decl.handlers = vec![sp(OnHandler {
        event: sp("start".to_string()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![sp(Stmt::Retire(Box::new(RetireStmt {
            target: None,
            knowledge_export: None,
        })))],
    })];
    let program = make_program(vec![TopLevel::Agent(Box::new(decl))]);
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![], None),
        &program,
        mock_registry(),
        None,
    );

    runtime.spawn_all().await.unwrap();
    let instances = runtime.instance_registry().clone();

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), runtime.run()).await;
    assert!(result.is_ok(), "warden timed out waiting for retired agent");
    assert!(result.unwrap().is_ok(), "warden returned error");
    assert!(
        instances.read().await.find_by_name("worker").is_empty(),
        "a retired agent is still listed in the instance registry"
    );
}

/// A concurrent observer that sees a supervised instance in the registry must
/// always find its subscriptions already on the bus (#575). No deterministic
/// hook exists between registration and subscription, so repeat spawn/observe
/// rounds with many subscriptions to widen the window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observed_instance_always_has_its_subscription() {
    for round in 0..300 {
        let mut decl = simple_agent("worker");
        decl.handlers.clear();
        decl.subscriptions.push(sp(SubscribeDecl {
            event_name: sp("ping".to_string()),
            filter: None,
        }));
        for i in 0..200 {
            decl.subscriptions.push(sp(SubscribeDecl {
                event_name: sp(format!("filler_{i}")),
                filter: None,
            }));
        }
        let program = make_program(vec![TopLevel::Agent(Box::new(decl))]);
        let bus: SharedEventBus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let instances = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let mut runtime = WardedRuntime::with_shared_infrastructure(
            test_warden("boss", vec!["worker"], vec![], None),
            &program,
            mock_registry(),
            None,
            bus.clone(),
            instances.clone(),
            None,
        );

        let spawn = tokio::spawn(async move { runtime.spawn_all().await });
        loop {
            if !instances.read().await.find_by_name("worker").is_empty() {
                let subs = subscription_count(&bus, "ping", "worker").await;
                assert!(
                    subs >= 1,
                    "round {round}: the instance was visible in the registry \
                     before its bus subscription existed"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
        spawn.await.unwrap().unwrap();
    }
}

// ── Issue #679: failure signals carry their origin instance ────────────────

/// `ward_action` traces for one failure type.
fn ward_actions(tracer: &forge::tracer::Tracer, failure_type: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "ward_action" && v["failure_type"].as_str() == Some(failure_type)
        })
        .count()
}

/// The instance ids of one managed agent, in start order (#677 traces them).
fn instance_ids(tracer: &forge::tracer::Tracer, agent: &str) -> Vec<String> {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentStarted" && v["agent"] == agent)
        .filter_map(|(_, v)| v["instance_id"].as_str().map(str::to_string))
        .collect()
}

/// The instance currently managed under `name`.
async fn current_instance_id(
    registry: &forge::runtime::instance_registry::SharedInstanceRegistry,
    name: &str,
) -> uuid::Uuid {
    registry
        .read()
        .await
        .find_by_name(name)
        .first()
        .map(|instance| instance.instance_id)
        .unwrap_or_else(|| panic!("no managed instance named {name}"))
}

/// Wait (bounded) until `agent` has been started `count` times.
async fn wait_for_started(tracer: &forge::tracer::Tracer, agent: &str, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && started_count(tracer, agent) < count {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        started_count(tracer, agent) >= count,
        "agent '{agent}' never reached {count} instances"
    );
}

/// A signal an instance sent about itself must not act once that instance has
/// been replaced: the replacement is not restarted and the replaced instance's
/// failure is not counted against it.
#[tokio::test]
async fn stale_origin_signal_does_not_restart_the_replacement() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let snapshots: forge::runtime::warded::SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    )
    .with_shared_snapshots(snapshots.clone());
    runtime.spawn_all().await.unwrap();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let replaced = current_instance_id(&registry, "worker").await;

    // Control: the same signal unwrapped acts on the current instance.
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&tracer, "worker", 2).await;
    assert_eq!(ward_actions(&tracer, "Crash"), 1);

    let ids = instance_ids(&tracer, "worker");
    assert_eq!(ids.len(), 2, "expected one restart, got {ids:?}");
    assert_ne!(ids[0], ids[1]);
    assert_eq!(
        ids[1],
        current_instance_id(&registry, "worker").await.to_string()
    );

    // The replaced instance's own signal: queue it, then fence with shutdown so
    // the supervisor returning proves the stale signal was handled — and dropped.
    signals
        .send(AgentSignal::From {
            origin: replaced,
            signal: Box::new(AgentSignal::Crash {
                agent_name: "worker".to_string(),
            }),
        })
        .await
        .unwrap();
    signals.send(AgentSignal::Shutdown).await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), warden)
        .await
        .expect("the warden did not return after shutdown")
        .expect("warden task join");
    assert!(result.is_ok(), "warden returned an error: {result:?}");

    assert_eq!(
        ward_actions(&tracer, "Crash"),
        1,
        "the replaced instance's signal acted on the replacement"
    );
    assert_eq!(
        instance_ids(&tracer, "worker").len(),
        2,
        "the replaced instance's signal started another instance"
    );
    // The dropped signal is named in the trace: kind, sender, replacement (#679).
    let drops: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "stale_signal_dropped")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(drops.len(), 1, "expected one traced drop, got {drops:?}");
    assert_eq!(drops[0]["warden"], "boss");
    assert_eq!(drops[0]["agent"], "worker");
    assert_eq!(drops[0]["signal"], "crash");
    assert_eq!(drops[0]["origin"], replaced.to_string());
    assert_eq!(drops[0]["current_instance_id"], ids[1]);
    let snapshots = snapshots.read().await;
    let snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot.name == "boss")
        .expect("the warden's snapshot");
    assert_eq!(
        snapshot.retry_counts.get("worker:Crash"),
        Some(&1),
        "the replaced instance's signal counted a retry against the replacement"
    );
}

/// Control: the same wrapped signal with the live instance as origin acts.
#[tokio::test]
async fn current_origin_signal_restarts_its_instance() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let current = current_instance_id(&registry, "worker").await;
    signals
        .send(AgentSignal::From {
            origin: current,
            signal: Box::new(AgentSignal::Crash {
                agent_name: "worker".to_string(),
            }),
        })
        .await
        .unwrap();

    wait_for_started(&tracer, "worker", 2).await;
    assert_eq!(ward_actions(&tracer, "Crash"), 1);
    assert_eq!(
        instance_ids(&tracer, "worker").len(),
        2,
        "the wrapped signal with the live origin restarted the instance"
    );
    warden.abort();
}

/// A provider whose first call never resolves — so the calling handler sits
/// inside its timeout — and whose later calls answer normally, so an agent
/// restarted after a timeout does not time out again.
struct PendingOnceProvider {
    inner: MockProvider,
    calls: Mutex<usize>,
    entered: Arc<AtomicBool>,
}

#[async_trait]
impl LLMProvider for PendingOnceProvider {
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
        let call = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if call == 1 {
            self.entered.store(true, Ordering::SeqCst);
            return std::future::pending::<Result<CompletionResponse, ProviderError>>().await;
        }
        self.inner.complete(request).await
    }
}

fn timeout_restart_policy() -> WardPolicy {
    WardPolicy {
        failure_type: sp(FailureType::Timeout),
        response: sp(WardResponse::Restart),
        scope: sp(WardScope::This),
        after_clauses: vec![],
    }
}

/// Wait (bounded) for one `ward_action` of `failure_type`.
async fn wait_for_ward_action(tracer: &forge::tracer::Tracer, failure_type: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && ward_actions(tracer, failure_type) == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        ward_actions(tracer, failure_type) > 0,
        "no {failure_type} ward_action arrived"
    );
}

/// The supervisor acts on a wrapped timeout signal while its origin is still
/// the instance under that name.
#[tokio::test]
async fn wrapped_timeout_signal_from_the_live_instance_produces_its_ward_action() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![timeout_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let current = current_instance_id(&registry, "worker").await;
    signals
        .send(AgentSignal::From {
            origin: current,
            signal: Box::new(AgentSignal::Timeout {
                agent_name: "worker".to_string(),
            }),
        })
        .await
        .unwrap();

    wait_for_ward_action(&tracer, "Timeout").await;
    assert_eq!(ward_actions(&tracer, "Timeout"), 1);
    assert_eq!(
        instance_ids(&tracer, "worker").len(),
        2,
        "the timed-out instance was not restarted"
    );
    warden.abort();
}

/// The same agent with its blocking `reason` call in `on start`, so the
/// handler runs without publishing anything. The `ping` subscription stays:
/// it keeps the instance's inbox open, so a restarted instance keeps running
/// after its start handler returns.
fn blocking_on_start_agent(name: &str) -> AgentDecl {
    let mut decl = blocking_agent(name);
    let mut handler = decl.handlers.remove(0);
    handler.node.event = sp("start".to_string());
    decl.handlers = vec![handler];
    decl.subscriptions
        .retain(|subscription| subscription.node.event_name.node == "ping");
    decl
}

/// A handler timeout names the instance that timed out: the signal the agent
/// hands its supervisor is wrapped with its own live instance id (#679).
#[tokio::test(start_paused = true)]
async fn handler_timeout_signal_carries_its_origin_instance() {
    let entered = Arc::new(AtomicBool::new(false));
    let mut registry = ProviderRegistry::new("pending");
    registry.register(
        "pending",
        Arc::new(PendingOnceProvider {
            inner: MockProvider::new("pending"),
            calls: Mutex::new(0),
            entered: entered.clone(),
        }),
    );

    let tracer = forge::tracer::Tracer::with_capture();
    let identity = AgentIdentity::new("worker");
    let decl = blocking_on_start_agent("worker");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut agent = AgentProcess::new_with_identity(
        identity.clone(),
        decl.clone(),
        None,
        Arc::new(registry),
        Some(tracer.clone()),
        make_program(vec![TopLevel::Agent(Box::new(decl))]),
        None,
        None,
        None,
    )
    .with_warden_signal(tx);

    // The paused clock advances to the handler's own timeout while the agent
    // waits on the provider: the signal is queued before `run` gives up.
    let result = agent.run().await;
    assert!(
        entered.load(Ordering::SeqCst),
        "the handler never reached the provider"
    );
    // The typed error keeps the message this failure carried before (#679), so
    // the supervisor can classify it as a timeout and no string assertion
    // changes.
    let err = result.expect_err("a timed-out handler must fail the run");
    assert_eq!(
        err.to_string(),
        "agent 'worker' handler 'start' timed out after 60s"
    );
    assert!(
        matches!(
            err,
            forge::runtime::executor::RuntimeError::HandlerTimeout { .. }
        ),
        "the timeout is not a typed error: {err:?}"
    );
    assert!(
        tracer
            .captured_log()
            .iter()
            .any(|(name, v)| name == "HandlerCompleted" && v["status"] == "timeout"),
        "the handler did not end by timeout"
    );

    match rx
        .try_recv()
        .expect("the timed-out handler never signalled")
    {
        AgentSignal::From { origin, signal } => {
            assert_eq!(
                origin, identity.instance_id,
                "the timeout signal names another instance as its origin"
            );
            match *signal {
                AgentSignal::Timeout { agent_name } => assert_eq!(agent_name, "worker"),
                other => panic!("expected a timeout signal, got {other:?}"),
            }
        }
        other => panic!("the timeout signal was not wrapped with its origin: {other:?}"),
    }
}

/// What one round of the handler-timeout scenario produced.
struct TimeoutOutcome {
    timeout_actions: usize,
    crash_actions: usize,
    starts: usize,
    worker_running: bool,
    /// Wrapped signals the supervisor read after the instance they came from
    /// was gone: exit-first rounds carry one, signal-first rounds none (#679).
    stale_drops: usize,
}

/// One real handler-timeout scenario, run to completion: a managed `worker`
/// whose `on start` provider call never resolves on its first call (so the
/// handler exceeds its timeout) beside a live `sibling`, supervised by a
/// warden whose only policy is `on timeout: restart`.
async fn timeout_round() -> TimeoutOutcome {
    let entered = Arc::new(AtomicBool::new(false));
    let mut providers = ProviderRegistry::new("pending");
    providers.register(
        "pending",
        Arc::new(PendingOnceProvider {
            inner: MockProvider::new("pending"),
            calls: Mutex::new(0),
            entered: entered.clone(),
        }),
    );
    let program = make_program(vec![
        TopLevel::Agent(Box::new(blocking_on_start_agent("worker"))),
        TopLevel::Agent(Box::new(ping_agent("sibling"))),
    ]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["worker", "sibling"],
            vec![timeout_restart_policy()],
            None,
        ),
        &program,
        Arc::new(providers),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let timed_out = current_instance_id(&registry, "worker").await;
    let warden = tokio::spawn(async move { runtime.run().await });

    // The worker is inside its provider call, so its handler timeout is the
    // only thing the clock can fire. The supervisor's poll loop never lets a
    // paused runtime idle, so these waits yield instead of sleeping (a paused
    // `sleep` would never resolve); they are bounded by real time.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    assert!(
        entered.load(Ordering::SeqCst),
        "the worker never entered its start handler"
    );
    tokio::time::advance(std::time::Duration::from_secs(61)).await;

    // The action precedes the restart it asked for, so waiting for the
    // replacement covers both; the fence below proves what else was queued.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && started_count(&tracer, "worker") < 2 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        started_count(&tracer, "worker"),
        2,
        "the timed-out worker was not restarted"
    );
    assert_ne!(
        current_instance_id(&registry, "worker").await,
        timed_out,
        "the restarted worker kept the timed-out instance"
    );
    let worker_running = !registry.read().await.find_by_name("worker").is_empty();

    // Shutdown is queued behind whatever the round still carries, so the
    // supervisor returning proves every queued signal was handled.
    signals.send(AgentSignal::Shutdown).await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), warden)
        .await
        .expect("the supervisor did not return after shutdown")
        .expect("supervisor task join");
    assert!(
        result.is_ok(),
        "the supervisor returned an error: {result:?}"
    );

    TimeoutOutcome {
        timeout_actions: ward_actions(&tracer, "Timeout"),
        crash_actions: ward_actions(&tracer, "Crash"),
        starts: started_count(&tracer, "worker"),
        worker_running,
        stale_drops: tracer
            .captured_log()
            .iter()
            .filter(|(name, v)| name == "stale_signal_dropped" && v["agent"] == "worker")
            .count(),
    }
}

/// A handler timeout reaches the timeout policy in either delivery order: the
/// supervisor may read the queued `Timeout` signal first, or the agent's exit
/// first (and then the queued signal is stale). That order is a scheduler coin
/// flip, so the scenario is repeated: every round must end the same way —
/// exactly one timeout action, no crash action, the worker running again — and
/// the rounds must show both orders, or the test proved only one of them.
#[tokio::test(start_paused = true)]
async fn handler_timeout_acts_once_in_either_delivery_order() {
    let mut signal_first = 0;
    let mut exit_first = 0;
    for round in 0..20 {
        let outcome = timeout_round().await;
        assert!(
            outcome.stale_drops <= 1,
            "round {round}: {} stale signals for one dispatch",
            outcome.stale_drops
        );
        if outcome.stale_drops == 1 {
            exit_first += 1;
        } else {
            signal_first += 1;
        }
        assert_eq!(
            outcome.timeout_actions, 1,
            "round {round}: the timeout was acted on {} times, not once",
            outcome.timeout_actions
        );
        assert_eq!(
            outcome.crash_actions, 0,
            "round {round}: the timeout was also classified as a crash"
        );
        assert_eq!(
            outcome.starts, 2,
            "round {round}: the worker was not restarted exactly once"
        );
        assert!(
            outcome.worker_running,
            "round {round}: the worker is not running after its restart"
        );
    }
    assert!(
        signal_first > 0 && exit_first > 0,
        "the scenario only ever took one delivery order: signal-first {signal_first}, \
         exit-first {exit_first}"
    );
}

// ── One dispatch that trips both detectors signals once (#679) ──────────────

/// A live worker with a `ping` subscription (so its inbox stays open) whose
/// `ping` handler only says something: a handler that records no turn, so the
/// detector state a test places is the state the dispatch sees.
fn stuck_and_ping_agent(name: &str) -> AgentDecl {
    let mut decl = ping_agent(name);
    decl.stuck_policy = Some(sp(StuckPolicy {
        turns: None,
        body: vec![sp(Stmt::Say(sp(Expr::Template(vec![sp(
            TemplatePart::Text("local stuck policy ran".to_string()),
        )]))))],
    }));
    decl
}

/// True once the trace holds a `say` of `text`.
fn said(tracer: &forge::tracer::Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, v)| name == "say" && v["text"] == text)
}

/// One dispatch into a live managed `worker` whose stuck detector already holds
/// six turns of one repeated response at `confidence` — past the default
/// threshold of three, and `is_stuck` on similarity either way. The trace is
/// returned once the supervisor handled the dispatch and its run ended.
async fn detector_dispatch_scenario(
    confidence: f32,
    expect: &str,
    policies: Vec<WardPolicy>,
) -> forge::tracer::Tracer {
    let program = make_program(vec![TopLevel::Agent(Box::new(stuck_and_ping_agent(
        "worker",
    )))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], policies, None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let warden = tokio::spawn(async move { runtime.run().await });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let start_completed = tracer.captured_log().iter().any(|(name, v)| {
            name == "HandlerCompleted"
                && v["agent"] == "worker"
                && v["handler"] == "start"
                && v["status"] == "success"
        });
        if start_completed && !registry.read().await.find_by_name("worker").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        tracer.captured_log().iter().any(|(name, v)| {
            name == "HandlerCompleted"
                && v["agent"] == "worker"
                && v["handler"] == "start"
                && v["status"] == "success"
        }),
        "worker start handler did not complete before detector injection"
    );
    let context = registry
        .read()
        .await
        .find_by_name("worker")
        .first()
        .and_then(|instance| instance.context.clone())
        .expect("the live worker registered no context");
    for _ in 0..6 {
        context
            .lock()
            .unwrap()
            .stuck_detector
            .record_turn(TurnRecord {
                response_text: "the same answer".to_string(),
                confidence,
                memory_hash: 7,
            });
    }

    publish_event(&bus, "ping").await;
    wait_for_ward_action(&tracer, expect).await;

    // The fence: shutdown is queued behind whatever the dispatch still carries,
    // so the supervisor returning proves nothing else was acted on.
    let _ = signals.send(AgentSignal::Shutdown).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), warden)
        .await
        .expect("the supervisor did not return after shutdown")
        .expect("supervisor task join")
        .expect("the supervisor returned an error");
    tracer
}

/// Stuck and hallucinating in the same dispatch is one failure of one instance,
/// and the more specific failure reaches the supervisor: one hallucination
/// action, no stuck action — while the agent's own stuck policy body still runs.
#[tokio::test]
async fn one_dispatch_that_is_stuck_and_hallucinating_signals_once() {
    let tracer = detector_dispatch_scenario(
        0.1,
        "Hallucination",
        vec![stuck_restart_policy(), hallucination_escalate_policy()],
    )
    .await;

    assert_eq!(
        ward_actions(&tracer, "Hallucination"),
        1,
        "the dispatch did not produce exactly one hallucination action"
    );
    assert_eq!(
        ward_actions(&tracer, "Stuck"),
        0,
        "the stuck signal was not skipped, so the supervisor acted twice"
    );
    let actions: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "ward_action")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(actions.len(), 1, "one dispatch produced {actions:?}");
    assert_eq!(actions[0]["response"], "Escalate");
    assert_eq!(actions[0]["failure_type"], "Hallucination");
    assert!(
        said(&tracer, "local stuck policy ran"),
        "the winning hallucination signal skipped the agent's own stuck policy"
    );
}

/// The control: the same dispatch with confident turns is stuck alone, so the
/// stuck policy still restarts the worker.
#[tokio::test]
async fn one_dispatch_that_is_stuck_alone_signals_stuck() {
    let tracer = detector_dispatch_scenario(
        0.9,
        "Stuck",
        vec![stuck_restart_policy(), hallucination_escalate_policy()],
    )
    .await;

    assert_eq!(
        ward_actions(&tracer, "Stuck"),
        1,
        "the dispatch did not produce exactly one stuck action"
    );
    assert_eq!(
        ward_actions(&tracer, "Hallucination"),
        0,
        "a confident dispatch was reported as hallucinating"
    );
    assert_eq!(
        started_count(&tracer, "worker"),
        2,
        "the stuck worker was not restarted"
    );
    assert!(
        said(&tracer, "local stuck policy ran"),
        "the agent's own stuck policy did not run"
    );
}

/// Both detectors with only a stuck policy: the unhandled hallucination signal
/// takes no action, and the stuck signal restarts the worker once.
#[tokio::test]
async fn both_detectors_with_only_stuck_policy_restart_worker() {
    let tracer = detector_dispatch_scenario(0.1, "Stuck", vec![stuck_restart_policy()]).await;

    assert_eq!(
        ward_actions(&tracer, "Stuck"),
        1,
        "the dispatch did not produce exactly one stuck action"
    );
    assert_eq!(
        ward_actions(&tracer, "Hallucination"),
        0,
        "an unconfigured hallucination policy must take no action"
    );
    let actions: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "ward_action")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(actions.len(), 1, "one dispatch produced {actions:?}");
    assert_eq!(actions[0]["failure_type"], "Stuck");
    assert_eq!(actions[0]["response"], "Restart");
    assert_eq!(
        started_count(&tracer, "worker"),
        2,
        "the stuck worker was not replaced"
    );
}

/// Both detectors with only a hallucination policy: the hallucination signal
/// restarts the worker, and the stuck signal from the replaced instance is
/// dropped as stale.
#[tokio::test]
async fn both_detectors_with_only_hallucination_policy_replace_worker() {
    let tracer =
        detector_dispatch_scenario(0.1, "Hallucination", vec![hallucination_restart_policy()])
            .await;

    assert_eq!(
        ward_actions(&tracer, "Hallucination"),
        1,
        "the dispatch did not produce exactly one hallucination action"
    );
    assert_eq!(
        ward_actions(&tracer, "Stuck"),
        0,
        "the stale stuck signal must not act on the replacement"
    );
    let actions: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "ward_action")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(actions.len(), 1, "one dispatch produced {actions:?}");
    assert_eq!(actions[0]["failure_type"], "Hallucination");
    assert_eq!(actions[0]["response"], "Restart");
    assert_eq!(
        started_count(&tracer, "worker"),
        2,
        "the worker was not replaced"
    );
    let stale: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "stale_signal_dropped")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(stale.len(), 1, "expected one stale drop, got {stale:?}");
    assert_eq!(stale[0]["agent"], "worker");
    assert_eq!(stale[0]["signal"], "stuck");
}

// ── Issue #680: restart lineage and `ward_action` identity ─────────────────

/// The `AgentStarted` lineage of one managed agent, in start order:
/// (instance_id, attempt, previous_instance_id).
fn lineage(tracer: &forge::tracer::Tracer, agent: &str) -> Vec<(String, u64, Option<String>)> {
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

/// The single `ward_action` of `failure_type` as (`instance_id`, `attempt`).
fn ward_action_identity(tracer: &forge::tracer::Tracer, failure_type: &str) -> (String, u64) {
    let actions: Vec<serde_json::Value> = tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "ward_action" && v["failure_type"] == failure_type)
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(
        actions.len(),
        1,
        "expected one {failure_type} action: {actions:?}"
    );
    (
        actions[0]["instance_id"]
            .as_str()
            .expect("a scoped ward_action carries its instance_id")
            .to_string(),
        actions[0]["attempt"]
            .as_u64()
            .expect("a scoped ward_action carries its attempt"),
    )
}

/// One supervised `worker` (`crashing_agent`) under a warden with `policies`,
/// driven in the background.
struct SupervisedWorker {
    tracer: forge::tracer::Tracer,
    registry: forge::runtime::instance_registry::SharedInstanceRegistry,
    bus: SharedEventBus,
    signals: tokio::sync::mpsc::Sender<AgentSignal>,
    supervisor: tokio::task::JoinHandle<Result<(), forge::runtime::executor::RuntimeError>>,
}

impl SupervisedWorker {
    /// The instance currently managed under `worker`.
    async fn current(&self) -> uuid::Uuid {
        current_instance_id(&self.registry, "worker").await
    }

    /// Queue `Shutdown` behind everything the round still carries, wait for
    /// the supervisor and hand back the tracer: the trace is complete once it
    /// returns.
    async fn shutdown(self) -> forge::tracer::Tracer {
        self.signals.send(AgentSignal::Shutdown).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), self.supervisor)
            .await
            .expect("the supervisor did not return after shutdown")
            .expect("supervisor task join")
            .expect("the supervisor returned an error");
        self.tracer
    }
}

async fn supervised_worker(policies: Vec<WardPolicy>) -> SupervisedWorker {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], policies, None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    SupervisedWorker {
        tracer,
        registry,
        bus,
        signals,
        supervisor,
    }
}

/// Every supervised recreation chains to the instance it replaced: two
/// restarts produce attempts 1, 2, 3, each replacement naming its predecessor.
#[tokio::test]
async fn a_restart_chains_each_new_instance_to_its_predecessor() {
    let scenario = supervised_worker(vec![crash_restart_policy()]).await;

    for instances in 2..=3 {
        scenario
            .signals
            .send(AgentSignal::Crash {
                agent_name: "worker".to_string(),
            })
            .await
            .unwrap();
        wait_for_started(&scenario.tracer, "worker", instances).await;
    }
    let tracer = scenario.shutdown().await;

    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 3, "expected two restarts: {lineage:?}");
    assert_eq!(lineage[0].1, 1, "{lineage:?}");
    assert_eq!(
        lineage[0].2, None,
        "a first instance has no predecessor: {lineage:?}"
    );
    assert_eq!(lineage[1].1, 2, "{lineage:?}");
    assert_eq!(
        lineage[1].2.as_deref(),
        Some(lineage[0].0.as_str()),
        "the first restart did not chain to the first instance: {lineage:?}"
    );
    assert_eq!(lineage[2].1, 3, "{lineage:?}");
    assert_eq!(
        lineage[2].2.as_deref(),
        Some(lineage[1].0.as_str()),
        "the second restart did not chain to the second instance: {lineage:?}"
    );
}

/// The `ward_action` of one restart names the affected, pre-intervention
/// instance — attempt 1 — in both delivery orders: the supervisor reads the
/// failure signal first (the instance is still live) or the agent's exit first
/// (the completion path already removed it).
#[tokio::test]
async fn ward_action_names_the_failing_instance_in_both_delivery_orders() {
    // Signal first: the injected crash reaches the supervisor while the
    // instance is live, so nothing was removed before the decision was traced.
    let scenario = supervised_worker(vec![crash_restart_policy()]).await;
    let first = scenario.current().await;
    scenario
        .signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&scenario.tracer, "worker", 2).await;
    let tracer = scenario.shutdown().await;
    assert_eq!(
        ward_action_identity(&tracer, "Crash"),
        (first.to_string(), 1),
        "the signal-first action lost the instance that failed"
    );

    // Exit first: the handler fails, the completion path forgets the instance
    // and only then reads the failure.
    let scenario = supervised_worker(vec![crash_restart_policy()]).await;
    let first = scenario.current().await;
    publish_trigger(&scenario.bus).await;
    wait_for_started(&scenario.tracer, "worker", 2).await;
    let tracer = scenario.shutdown().await;
    assert_eq!(
        ward_action_identity(&tracer, "Crash"),
        (first.to_string(), 1),
        "the exit-first action lost the instance that exited"
    );
}

/// A `scope: all` restart advances every sibling's own lineage by one, and the
/// one failure still produces exactly one `ward_action`.
#[tokio::test]
async fn a_scope_all_restart_advances_every_siblings_own_lineage() {
    let program = make_program(vec![
        TopLevel::Agent(Box::new(crashing_agent("crasher"))),
        TopLevel::Agent(Box::new(ping_agent("sibling"))),
    ]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden(
            "boss",
            vec!["crasher", "sibling"],
            vec![crash_restart_all_policy()],
            None,
        ),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    wait_for_started(&tracer, "crasher", 1).await;
    wait_for_started(&tracer, "sibling", 1).await;
    let first: Vec<(String, String)> = ["crasher", "sibling"]
        .iter()
        .map(|agent| {
            let lineage = lineage(&tracer, agent);
            assert_eq!(lineage[0].1, 1, "{agent}: {lineage:?}");
            (agent.to_string(), lineage[0].0.clone())
        })
        .collect();

    // Both instances are live: the crasher's crash signal is injected, so the
    // scope sibling is up to be restarted by the scope.
    signals
        .send(AgentSignal::Crash {
            agent_name: "crasher".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&tracer, "crasher", 2).await;
    wait_for_started(&tracer, "sibling", 2).await;
    signals.send(AgentSignal::Shutdown).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
        .await
        .expect("the supervisor did not return after shutdown")
        .expect("supervisor task join")
        .expect("the supervisor returned an error");

    for (agent, first) in first {
        let lineage = lineage(&tracer, &agent);
        assert_eq!(lineage.len(), 2, "{agent}: one scope restart: {lineage:?}");
        assert_eq!(lineage[1].1, 2, "{agent}: {lineage:?}");
        assert_eq!(
            lineage[1].2.as_deref(),
            Some(first.as_str()),
            "{agent}: the scope restart did not chain to its own instance: {lineage:?}"
        );
    }
    assert_eq!(
        ward_actions(&tracer, "Crash"),
        1,
        "the scope siblings added a warden event"
    );
}

/// Mixed failure types on one agent advance one lineage, independently of the
/// per-type retry counters: timeout then crash give attempts 1, 2, 3, and each
/// action names the instance it was decided against.
#[tokio::test]
async fn mixed_failure_types_advance_one_lineage() {
    let scenario = supervised_worker(vec![timeout_restart_policy(), crash_restart_policy()]).await;

    scenario
        .signals
        .send(AgentSignal::Timeout {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&scenario.tracer, "worker", 2).await;
    publish_trigger(&scenario.bus).await;
    wait_for_started(&scenario.tracer, "worker", 3).await;
    let tracer = scenario.shutdown().await;

    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 3, "{lineage:?}");
    assert_eq!(
        lineage
            .iter()
            .map(|(_, attempt, _)| *attempt)
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "{lineage:?}"
    );
    assert_eq!(
        lineage[1].2.as_deref(),
        Some(lineage[0].0.as_str()),
        "{lineage:?}"
    );
    assert_eq!(
        lineage[2].2.as_deref(),
        Some(lineage[1].0.as_str()),
        "{lineage:?}"
    );
    assert_eq!(
        ward_action_identity(&tracer, "Timeout"),
        (lineage[0].0.clone(), 1),
        "the timeout action lost the instance that timed out"
    );
    assert_eq!(
        ward_action_identity(&tracer, "Crash"),
        (lineage[1].0.clone(), 2),
        "the crash action lost the instance that crashed"
    );
}

/// The instance registry and the trace agree on the instance id before and
/// after a restart.
#[tokio::test]
async fn the_registry_holds_the_traced_instance_before_and_after_a_restart() {
    let scenario = supervised_worker(vec![crash_restart_policy()]).await;

    wait_for_started(&scenario.tracer, "worker", 1).await;
    let first = scenario.current().await;
    assert_eq!(
        lineage(&scenario.tracer, "worker")[0].0,
        first.to_string(),
        "the registry id and the traced instance id differ before the restart"
    );

    scenario
        .signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&scenario.tracer, "worker", 2).await;

    let second = scenario.current().await;
    assert_ne!(second, first, "the restart kept the registry entry");
    assert_eq!(
        lineage(&scenario.tracer, "worker")[1].0,
        second.to_string(),
        "the registry id and the traced instance id differ after the restart"
    );
    scenario.shutdown().await;
}

/// After a restart the summary holds two rows: the failing instance carries the
/// one warden event, its replacement none, and no intervention lands outside an
/// agent.
#[tokio::test]
async fn a_restart_counts_its_warden_event_on_the_failing_instance() {
    let scenario = supervised_worker(vec![crash_restart_policy()]).await;
    let stats = scenario.tracer.stats();

    scenario
        .signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .unwrap();
    wait_for_started(&scenario.tracer, "worker", 2).await;
    scenario.shutdown().await;

    let snapshot = stats.snapshot();
    let rows: Vec<_> = snapshot
        .by_agent
        .iter()
        .filter(|row| row.identity.agent == "worker")
        .collect();
    assert_eq!(rows.len(), 2, "expected one row per instance: {snapshot:?}");
    assert_eq!(rows[0].identity.attempt, 1, "{snapshot:?}");
    assert_eq!(rows[1].identity.attempt, 2, "{snapshot:?}");
    assert_eq!(
        rows[0].bucket.warden_events, 1,
        "the failing instance did not carry its warden event: {snapshot:?}"
    );
    assert_eq!(
        rows[1].bucket.warden_events, 0,
        "the replacement counted its predecessor's warden event: {snapshot:?}"
    );
    assert_eq!(
        snapshot.outside_agent.warden_events, 0,
        "an intervention was counted outside an agent: {snapshot:?}"
    );
    assert_eq!(snapshot.total().warden_events, 1, "{snapshot:?}");
}

/// A refused spawn leaves no lineage entry: the next admitted instance is still
/// a first attempt and names no predecessor that never started (#680 review).
#[tokio::test]
async fn a_refused_spawn_does_not_advance_the_lineage() {
    let program = make_program(vec![TopLevel::Agent(Box::new(ping_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );

    let sealed = RunOwner::new();
    sealed.seal();
    runtime.set_run_owner(sealed);
    runtime
        .spawn_all()
        .await
        .expect_err("a sealed run owner must refuse the spawn");
    assert_eq!(
        started_count(&tracer, "worker"),
        0,
        "the refused spawn started an instance"
    );

    runtime.set_run_owner(RunOwner::new());
    runtime.spawn_all().await.unwrap();
    wait_for_started(&tracer, "worker", 1).await;

    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 1, "{lineage:?}");
    assert_eq!(
        lineage[0].1, 1,
        "the refused spawn advanced the lineage: {lineage:?}"
    );
    assert_eq!(
        lineage[0].2, None,
        "the first admitted instance names a predecessor that never started: {lineage:?}"
    );
}

/// A released name starts a fresh lineage: adopted again, its next spawn is a
/// first attempt that names no instance from before the release (#680 review).
#[tokio::test]
async fn a_released_name_starts_a_new_lineage_when_adopted_again() {
    let program = make_program(vec![TopLevel::Agent(Box::new(crashing_agent("worker")))]);
    let tracer = forge::tracer::Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        test_warden("boss", vec!["worker"], vec![crash_restart_policy()], None),
        &program,
        mock_registry(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.unwrap();
    wait_for_started(&tracer, "worker", 1).await;

    runtime.release("worker");
    runtime.adopt(
        "worker",
        AgentBlueprint {
            decl: crashing_agent("worker"),
            states: None,
            program: program.clone(),
            registry: mock_registry(),
            tracer: Some(tracer.clone()),
            skill_executor: None,
            shared_knowledge_store: None,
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
    wait_for_started(&tracer, "worker", 2).await;
    signals.send(AgentSignal::Shutdown).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
        .await
        .expect("the supervisor did not return after shutdown")
        .expect("supervisor task join")
        .expect("the supervisor returned an error");

    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 2, "{lineage:?}");
    assert_ne!(
        lineage[0].0, lineage[1].0,
        "the restart reused the first instance id"
    );
    assert_eq!(
        lineage[1].1, 1,
        "a re-adopted name continued the lineage release should have cleared: {lineage:?}"
    );
    assert_eq!(
        lineage[1].2, None,
        "a re-adopted name names a predecessor from before the release: {lineage:?}"
    );
}
