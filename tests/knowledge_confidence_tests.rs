// Confidence of learned knowledge (#849): `learn` stores the confidence of
// the value it stores and reading an entry back is never more certain than it.

use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use tempfile::TempDir;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(MockProvider::new("mock").with_default("ok")));
    Arc::new(registry)
}

async fn dispatch_event(
    source: &str,
    event: &str,
    params: HashMap<String, ConfidentValue>,
) -> ConfidentValue {
    let program = forge::parser::parse(source).expect("parse should succeed");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent in program");
    let agent = AgentProcess::new(
        agent_decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );
    agent
        .dispatch(event, params)
        .await
        .expect("dispatch should succeed")
        .expect("handler should return a value")
}

fn text_param(text: &str, confidence: Option<f32>) -> ConfidentValue {
    match confidence {
        Some(c) => ConfidentValue::from_llm(Value::Text(text.to_string()), c),
        None => ConfidentValue::unknown(Value::Text(text.to_string())),
    }
}

#[tokio::test]
async fn answer_that_is_not_sure_is_learned_and_read_back_not_sure() {
    let tmp = TempDir::new().unwrap();
    let store = tmp.path().join("store").to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"agent learner
  knowledge store: "{store}"
  on remember(answer: Text)
    learn answer
    prior = recall "marker"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
"#
    );
    let mut params = HashMap::new();
    params.insert(
        "answer".to_string(),
        text_param("marker fact", Some(0.7)),
    );
    let result = dispatch_event(&source, "remember", params).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "an answer learned with 0.7 must be recalled unsure, got: {:?}",
        result.value
    );
    assert_eq!(result.confidence, Some(0.7));
}
