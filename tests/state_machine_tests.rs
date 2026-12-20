use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::{
    AgentDecl, BinOp, Expr, FailPolicy, OnHandler, Program, RequiresClause, Span, Spanned,
    StateTransition, StatesDecl, Stmt, TemplatePart,
};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::state_machine::{StateError, StateMachine};
use forge::runtime::storage::ForgeStorage;

fn spanned<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

fn game_phase_decl() -> StatesDecl {
    StatesDecl {
        name: spanned("GamePhase".to_string()),
        transitions: vec![
            spanned(StateTransition {
                from: spanned("waiting".to_string()),
                to: spanned("playing".to_string()),
                condition: None,
            }),
            spanned(StateTransition {
                from: spanned("playing".to_string()),
                to: spanned("finished".to_string()),
                condition: None,
            }),
        ],
    }
}

#[test]
fn initial_state_is_first_from() {
    let sm = StateMachine::new(&game_phase_decl());
    assert!(sm.is_in("waiting"));
    assert!(!sm.is_in("playing"));
}

#[test]
fn legal_transition_succeeds() {
    let mut sm = StateMachine::new(&game_phase_decl());
    assert!(sm.transition("playing").is_ok());
    assert!(sm.is_in("playing"));
}

#[test]
fn illegal_transition_returns_error() {
    let mut sm = StateMachine::new(&game_phase_decl());
    let result = sm.transition("finished");
    assert!(
        matches!(result, Err(StateError::IllegalTransition { ref from, ref to })
        if from == "waiting" && to == "finished")
    );
}

#[test]
fn chained_legal_transitions() {
    let mut sm = StateMachine::new(&game_phase_decl());
    sm.transition("playing").unwrap();
    sm.transition("finished").unwrap();
    assert!(sm.is_in("finished"));
}

#[test]
fn terminal_state_rejects_all_transitions() {
    let mut sm = StateMachine::new(&game_phase_decl());
    sm.transition("playing").unwrap();
    sm.transition("finished").unwrap();
    let result = sm.transition("waiting");
    assert!(matches!(result, Err(StateError::IllegalTransition { .. })));
}

fn closed_lifecycle_decl() -> StatesDecl {
    StatesDecl {
        name: spanned("Lifecycle".to_string()),
        transitions: vec![
            spanned(StateTransition {
                from: spanned("waiting".to_string()),
                to: spanned("open".to_string()),
                condition: None,
            }),
            spanned(StateTransition {
                from: spanned("open".to_string()),
                to: spanned("closed".to_string()),
                condition: None,
            }),
        ],
    }
}

#[test]
fn state_machine_terminal_state_survives_set_current() {
    let mut sm = StateMachine::new(&closed_lifecycle_decl());

    sm.set_current("closed");
    assert_eq!(sm.current, "closed");
    assert!(sm.transition("waiting").is_err());
    assert_eq!(sm.current, "closed");

    sm.set_current("nope");
    assert_eq!(sm.current, "closed");
}

fn empty_program() -> Program {
    Program {
        boundary: None,
        items: vec![],
    }
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default("mock response");
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn simple_agent(handlers: Vec<Spanned<OnHandler>>) -> AgentDecl {
    AgentDecl {
        exportable: false,
        name: spanned("test_agent".into()),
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
        warden_override: Vec::new(),
        handlers,
        stuck_policy: None,
    }
}

fn handler(
    event: &str,
    requires: Vec<Spanned<RequiresClause>>,
    body: Vec<Spanned<Stmt>>,
) -> Spanned<OnHandler> {
    spanned(OnHandler {
        event: spanned(event.into()),
        params: vec![],
        payload_type: None,
        requires,
        body,
    })
}

fn transition_handler(event: &str, state: &str) -> Spanned<OnHandler> {
    handler(
        event,
        vec![],
        vec![spanned(Stmt::TransitionTo(spanned(state.into())))],
    )
}

#[tokio::test]
async fn state_machine_terminal_lifecycle_state_restores_across_agents() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());

    let guarded = handler(
        "guarded",
        vec![spanned(RequiresClause {
            condition: spanned(Expr::BinOp(
                Box::new(spanned(Expr::Ident("lifecycle".into()))),
                spanned(BinOp::Eq),
                Box::new(spanned(Expr::Ident("waiting".into()))),
            )),
            on_fail: Some(spanned(FailPolicy::Crash)),
        })],
        vec![spanned(Stmt::Give(
            spanned(Expr::Template(vec![spanned(TemplatePart::Text(
                "should not run".into(),
            ))])),
            vec![],
        ))],
    );
    let decl = simple_agent(vec![
        transition_handler("open", "open"),
        transition_handler("close", "closed"),
        guarded,
    ]);
    let states = closed_lifecycle_decl();

    let agent = AgentProcess::new(
        decl.clone(),
        Some(&states),
        mock_registry(),
        None,
        empty_program(),
        Some(storage.clone()),
        None,
        None,
    );
    agent.dispatch("open", HashMap::new()).await.unwrap();
    agent.dispatch("close", HashMap::new()).await.unwrap();
    assert_eq!(
        agent
            .context()
            .lock()
            .unwrap()
            .state_machine
            .as_ref()
            .unwrap()
            .current,
        "closed"
    );

    let restored = AgentProcess::new(
        decl,
        Some(&states),
        mock_registry(),
        None,
        empty_program(),
        Some(storage),
        None,
        None,
    );
    assert_eq!(
        restored
            .context()
            .lock()
            .unwrap()
            .state_machine
            .as_ref()
            .unwrap()
            .current,
        "closed"
    );
    assert!(restored.dispatch("guarded", HashMap::new()).await.is_err());
}
