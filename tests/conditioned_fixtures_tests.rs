// FORGE conditioned-fixture tests (#835): the corrected fixture programs
// check, and every handler with a transition runs with a mock provider.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use forge::ast::*;
use forge::compose::{merge_programs, SourceFile};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::parser::parse;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::knowledge_store::KnowledgeStore;
use forge::runtime::storage::ForgeStorage;

fn mock_registry(mock: MockProvider) -> Arc<ProviderRegistry> {
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn text_param(key: &str, val: &str) -> (String, ConfidentValue) {
    (
        key.to_string(),
        ConfidentValue::deterministic(Value::Text(val.to_string())),
    )
}

fn number_param(key: &str, val: f64) -> (String, ConfidentValue) {
    (
        key.to_string(),
        ConfidentValue::deterministic(Value::Number(val)),
    )
}

fn find_agent(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("agent '{name}' not found"))
}

fn find_states(program: &Program, name: &str) -> Option<StatesDecl> {
    program.items.iter().find_map(|item| match &item.node {
        TopLevel::States(s) if s.name.node == name => Some(s.clone()),
        _ => None,
    })
}

fn read_source_file(path: &str) -> SourceFile {
    let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let program = parse(&source).unwrap_or_else(|e| panic!("parse {path}: {e:?}"));
    SourceFile {
        path: path.to_string(),
        source,
        program,
    }
}

fn sensei_program() -> Program {
    let files: Vec<SourceFile> = [
        "tests/fixtures/sensei/shared/types.forge",
        "tests/fixtures/sensei/shared/events.forge",
        "tests/fixtures/sensei/shared/states.forge",
        "tests/fixtures/sensei/server/tasks.forge",
        "tests/fixtures/sensei/server/flows.forge",
        "tests/fixtures/sensei/server/agent.forge",
        "tests/fixtures/sensei/server/web.forge",
    ]
    .into_iter()
    .map(read_source_file)
    .collect();
    merge_programs(&files)
        .expect("sensei fixture files merge")
        .program
}

fn temp_knowledge_store(dir: &tempfile::TempDir) -> Arc<Mutex<KnowledgeStore>> {
    let path = dir.path().join("knowledge");
    Arc::new(Mutex::new(
        KnowledgeStore::new(&path.to_string_lossy(), Some(100), None).unwrap(),
    ))
}

#[test]
fn corrected_fixtures_check_without_condition_errors() {
    let tictactoe = merge_programs(&[
        read_source_file("tests/fixtures/tictactoe/platform.forge"),
        read_source_file("tests/fixtures/tictactoe/room_agent.forge"),
    ])
    .expect("tictactoe fixture files merge")
    .program;
    let errs: Vec<_> = forge::checker::check_all(&tictactoe, "room_agent.forge")
        .into_iter()
        .filter(|d| matches!(d.kind, forge::diagnostic::DiagnosticKind::Error))
        .collect();
    assert!(errs.is_empty(), "tictactoe check: {errs:?}");
}

#[tokio::test]
async fn tictactoe_join_transition_uses_memory_player_count() {
    let room_program =
        parse(&std::fs::read_to_string("tests/fixtures/tictactoe/room_agent.forge").unwrap())
            .unwrap();
    let platform_program =
        parse(&std::fs::read_to_string("tests/fixtures/tictactoe/platform.forge").unwrap())
            .unwrap();
    let agent_decl = find_agent(&room_program, "room_agent");
    let states_decl = find_states(&room_program, "GamePhase");
    let mut items = platform_program.items.clone();
    items.extend(room_program.items.clone());
    let program = Program {
        boundary: None,
        items,
    };
    let agent = AgentProcess::new(
        agent_decl,
        states_decl.as_ref(),
        mock_registry(MockProvider::new("mock")),
        None,
        program,
        None,
        None,
        None,
    );
    {
        let mut ctx = agent.context().lock().unwrap();
        let blank_board: Vec<ConfidentValue> = (0..9)
            .map(|_| ConfidentValue::deterministic(Value::Text("_".to_string())))
            .collect();
        ctx.memory.set(
            "board",
            ConfidentValue::deterministic(Value::Array(blank_board)),
        );
        ctx.memory.set(
            "current_turn",
            ConfidentValue::deterministic(Value::Text("X".to_string())),
        );
    }

    agent
        .dispatch("join", HashMap::from([text_param("player", "X")]))
        .await
        .unwrap();
    {
        let ctx = agent.context().lock().unwrap();
        assert_eq!(
            ctx.state_machine.as_ref().unwrap().current,
            "waiting",
            "one player must not start the game"
        );
    }

    agent
        .dispatch("join", HashMap::from([text_param("player", "O")]))
        .await
        .unwrap();
    let ctx = agent.context().lock().unwrap();
    assert_eq!(
        ctx.state_machine.as_ref().unwrap().current,
        "playing",
        "the second join sees memory.player_count == 2"
    );
}

#[tokio::test]
async fn sensei_update_mastery_transitions_through_memory_conditions() {
    let program = sensei_program();
    let agent_decl = find_agent(&program, "forge_sensei");
    let states_decl = find_states(&program, "MasteryLevel");
    let tmp = tempfile::tempdir().unwrap();
    let agent = AgentProcess::new(
        agent_decl,
        states_decl.as_ref(),
        mock_registry(MockProvider::new("mock").with_default("mock response")),
        None,
        program,
        None,
        None,
        Some(temp_knowledge_store(&tmp)),
    );

    let cases = [(72.0, "apprentice"), (75.0, "journeyman"), (95.0, "expert")];
    for (score, expected) in cases {
        agent
            .dispatch(
                "update_mastery",
                HashMap::from([number_param("score", score)]),
            )
            .await
            .unwrap();
        let ctx = agent.context().lock().unwrap();
        assert_eq!(
            ctx.state_machine.as_ref().unwrap().current,
            expected,
            "update_mastery({score}) should transition to {expected}"
        );
    }
}

#[tokio::test]
async fn sensei_batch_assess_runs_with_mock_provider() {
    let program = sensei_program();
    let agent_decl = find_agent(&program, "forge_sensei");
    let states_decl = find_states(&program, "MasteryLevel");
    let tmp = tempfile::tempdir().unwrap();
    let agent = AgentProcess::new(
        agent_decl,
        states_decl.as_ref(),
        mock_registry(MockProvider::new("mock").with_default("mock response")),
        None,
        program,
        None,
        None,
        Some(temp_knowledge_store(&tmp)),
    );

    let result = agent
        .dispatch(
            "batch_assess",
            HashMap::from([
                (
                    "tests".to_string(),
                    ConfidentValue::deterministic(Value::Array(vec![])),
                ),
                (
                    "expectations".to_string(),
                    ConfidentValue::deterministic(Value::Array(vec![])),
                ),
            ]),
        )
        .await
        .unwrap();
    assert!(
        result.is_some(),
        "batch_assess must return an AssessmentResult"
    );
    let ctx = agent.context().lock().unwrap();
    assert_eq!(
        ctx.state_machine.as_ref().unwrap().current,
        "novice",
        "a zero score does not meet the apprentice condition"
    );
}

#[tokio::test]
async fn sensei_specialist_learns_and_transitions_to_ready() {
    let program = sensei_program();
    let agent_decl = find_agent(&program, "specialist");
    let states_decl = find_states(&program, "SpecialistPhase");
    let tmp = tempfile::tempdir().unwrap();
    let agent = AgentProcess::new(
        agent_decl,
        states_decl.as_ref(),
        mock_registry(MockProvider::new("mock")),
        None,
        program,
        None,
        None,
        Some(temp_knowledge_store(&tmp)),
    );
    let params = HashMap::from([
        text_param("category", "FORGE"),
        text_param("content", "flows run stages in waves"),
        text_param("source", "test"),
        number_param("confidence", 0.9),
    ]);

    for _ in 0..4 {
        agent
            .dispatch("LearnedInsight", params.clone())
            .await
            .unwrap();
        let ctx = agent.context().lock().unwrap();
        assert_eq!(ctx.state_machine.as_ref().unwrap().current, "learning");
    }
    agent
        .dispatch("LearnedInsight", params.clone())
        .await
        .unwrap();
    let ctx = agent.context().lock().unwrap();
    assert_eq!(
        ctx.state_machine.as_ref().unwrap().current,
        "ready",
        "the fifth absorbed insight transitions to ready"
    );
    assert_eq!(
        format!("{}", ctx.memory.get("absorbed_count").unwrap().value),
        "5"
    );
}

#[tokio::test]
async fn wiki_reject_page_transitions_review_to_draft() {
    let program = merge_programs(&[
        read_source_file("tests/fixtures/wiki/server.forge"),
        read_source_file("tests/fixtures/wiki/shared.forge"),
    ])
    .expect("wiki fixture files merge")
    .program;
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("wiki.redb")).unwrap());
    let agent_decl = find_agent(&program, "content_manager");
    let states_decl = find_states(&program, "PageLifecycle");
    let agent = AgentProcess::new(
        agent_decl,
        states_decl.as_ref(),
        mock_registry(MockProvider::new("mock").with_default("mock response")),
        None,
        program,
        Some(storage.clone()),
        None,
        None,
    );

    agent
        .dispatch(
            "create_page",
            HashMap::from([
                text_param("slug", "reject-test"),
                text_param("title", "Reject Test"),
                text_param("content", "Content"),
            ]),
        )
        .await
        .unwrap();
    agent
        .dispatch(
            "submit_for_review",
            HashMap::from([text_param("slug", "reject-test")]),
        )
        .await
        .unwrap();
    let result = agent
        .dispatch(
            "reject_page",
            HashMap::from([text_param("slug", "reject-test")]),
        )
        .await
        .unwrap();
    assert!(
        matches!(result, Some(ref v) if matches!(&v.value, Value::Text(s) if s.contains("Rejected"))),
        "reject_page should succeed: {result:?}"
    );
    let ctx = agent.context().lock().unwrap();
    assert_eq!(
        ctx.state_machine.as_ref().unwrap().current,
        "draft",
        "review -> draft is unconditional after removing the condition"
    );
}
