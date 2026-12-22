// FORGE agent cleanup tests — issues #590, #637
//
// Verifies that timers, background commands, worktrees and shutdown traces are
// cleaned up on every agent exit path.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use forge::ast::*;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::tracer::Tracer;

// ── Helpers ──────────────────────────────────────────────────────────────────

fn spanned<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

fn empty_program() -> Program {
    Program {
        boundary: None,
        items: vec![],
    }
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default("mock response");
    mock_registry_with(Arc::new(mock))
}

fn mock_registry_with(provider: Arc<dyn forge::llm::LLMProvider>) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", provider);
    Arc::new(registry)
}

fn timer_field(name: &str, secs: u64) -> Spanned<TimerField> {
    spanned(TimerField {
        name: spanned(name.to_string()),
        duration: spanned(Duration {
            value: secs,
            unit: DurationUnit::Seconds,
        }),
    })
}

fn agent_with_handlers(
    name: &str,
    timers: Vec<Spanned<TimerField>>,
    handlers: Vec<Spanned<OnHandler>>,
) -> AgentDecl {
    AgentDecl {
        exportable: false,
        name: spanned(name.into()),
        lifecycle: None,
        memory: vec![],
        memory_persistent: false,
        knowledge: None,
        allows: Vec::new(),
        timers,
        schedules: vec![],
        correlates: vec![],
        webhooks: vec![],
        subscriptions: vec![],
        handlers,
        warden_override: Vec::new(),
        stuck_policy: None,
    }
}

fn start_handler(body: Vec<Spanned<Stmt>>) -> Spanned<OnHandler> {
    spanned(OnHandler {
        event: spanned("start".into()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body,
    })
}

fn start_timer(name: &str) -> Spanned<Stmt> {
    spanned(Stmt::StartTimer {
        name: spanned(name.into()),
        context: None,
    })
}

fn retire_self() -> Spanned<Stmt> {
    spanned(Stmt::Retire(Box::new(RetireStmt {
        target: None,
        knowledge_export: None,
    })))
}

fn timer_started(tracer: &Tracer, agent: &str, timer: &str) -> bool {
    tracer.captured_log().iter().any(|(name, value)| {
        name == "timer_started" && value["agent"] == agent && value["timer"] == timer
    })
}

async fn assert_no_timer_fired(agent: &mut AgentProcess) {
    tokio::time::sleep(StdDuration::from_secs(10)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        agent.timer_rx.try_recv().is_err(),
        "a cancelled timer still fired"
    );
}

// ── Step 1: every exit of run() cleans up resources ─────────────────────────

#[tokio::test(start_paused = true)]
async fn retire_in_on_start_cancels_timers() {
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "retirer",
        vec![timer_field("timeout", 5)],
        vec![start_handler(vec![start_timer("timeout"), retire_self()])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    let result = agent.run().await;
    assert!(result.is_ok(), "retire in on start failed: {result:?}");
    assert!(
        timer_started(&tracer, "retirer", "timeout"),
        "the timer never started before retire"
    );

    assert_no_timer_fired(&mut agent).await;
}

#[tokio::test(start_paused = true)]
async fn error_in_on_start_cancels_timers() {
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "failer",
        vec![timer_field("timeout", 5)],
        vec![start_handler(vec![
            start_timer("timeout"),
            spanned(Stmt::Give(spanned(Expr::Ident("missing".into())), vec![])),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    let result = agent.run().await;
    assert!(result.is_err(), "the failing on start handler returned Ok");
    assert!(
        timer_started(&tracer, "failer", "timeout"),
        "the timer never started before the handler errored"
    );

    assert_no_timer_fired(&mut agent).await;
}
