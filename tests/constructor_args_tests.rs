// Type constructors evaluate their arguments once, left to right (#832).

use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::TaskExecutor;
use forge::tracer::{RunStats, Tracer};

fn mock_registry(response: &str) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default(response)),
    );
    Arc::new(registry)
}

async fn run_program(source: &str) -> Vec<String> {
    let program = forge::parser::parse(source).expect("parse");
    let executor =
        TaskExecutor::new(program, mock_registry("mock response"), None).with_stdout_echo(false);
    executor.run().await.expect("run");
    executor.outputs()
}

async fn run_with_stats(source: &str, response: &str) -> (Vec<String>, Arc<RunStats>) {
    let program = forge::parser::parse(source).expect("parse");
    let tracer = Tracer::counting();
    let stats = tracer.stats();
    let executor =
        TaskExecutor::new(program, mock_registry(response), Some(tracer)).with_stdout_echo(false);
    executor.run().await.expect("run");
    (executor.outputs(), stats)
}

#[tokio::test]
async fn constructor_argument_side_effect_runs_once() {
    let source = r#"type Row
  v: Text

task f
  gives Text
  do
    say "f-called"
    give "value"

fn main
  r = Row(v: f())
  say r.v
"#;
    assert_eq!(run_program(source).await, vec!["f-called", "value"]);
}

#[tokio::test]
async fn constructor_arguments_evaluate_left_to_right_once_each() {
    let source = r#"type Row
  a: Text
  b: Text

task mark
  needs which: Text
  gives Text
  do
    say "eval-{which}"
    give which

fn main
  r = Row(a: mark("left"), b: mark("right"))
  say r.a
  say r.b
"#;
    assert_eq!(
        run_program(source).await,
        vec!["eval-left", "eval-right", "left", "right"]
    );
}

#[tokio::test]
async fn constructor_argument_model_call_is_counted_once() {
    let source = r#"use
  llm.reason

type Row
  v: Text

task ask
  gives Text
  do
    say "asked"
    give reason "Say hi"

fn main
  r = Row(v: ask())
  say r.v
"#;
    let (outputs, stats) = run_with_stats(source, "mock response").await;
    assert_eq!(outputs, vec!["asked", "mock response"]);
    assert_eq!(stats.llm_calls(), 1, "the model call must be charged once");
}

#[tokio::test]
async fn nested_constructors_evaluate_the_leaf_once() {
    let nested = (0..20).fold("f()".to_string(), |inner, _| format!("Row(v: {inner})"));
    let source = format!(
        r#"type Row
  v: Text

task f
  gives Text
  do
    say "leaf"
    give "ok"

fn main
  r = {nested}
  say "done"
"#
    );
    assert_eq!(run_program(&source).await, vec!["leaf", "done"]);
}

#[tokio::test]
async fn agent_result_non_number_confidence_is_zero() {
    let source = r#"task check
  gives Text
  do
    r = AgentResult(plan: "x", confidence: "high")
    when r.unreliable -> give "unreliable"
    else -> give "other"

fn main
  say check()
"#;
    assert_eq!(run_program(source).await, vec!["unreliable"]);
}

#[tokio::test]
async fn constructor_labels_positions_and_match_are_unchanged() {
    let source = r#"type Row
  v: Text

fn main
  labelled = Row(v: "labelled")
  say labelled.v
  positional = Row("positional")
  match positional
      Row(value) -> say value
      _ -> say "no match"
  tag = Row()
  match tag
      Row -> say "tag"
      _ -> say "no tag"
"#;
    assert_eq!(
        run_program(source).await,
        vec!["labelled", "positional", "tag"]
    );
}

#[tokio::test]
async fn constructor_keeps_record_shape_labels_positions_and_confidence() {
    let source = r#"type Row
  v: Text

agent worker
  on run(label: Text, positional: Text)
    give Row(v: label, positional)
"#;
    let program = forge::parser::parse(source).expect("parse");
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
        mock_registry("mock response"),
        None,
        program,
        None,
        None,
        None,
    );
    let mut params = HashMap::new();
    params.insert(
        "label".to_string(),
        ConfidentValue::from_llm(Value::Text("lab".to_string()), 0.7),
    );
    params.insert(
        "positional".to_string(),
        ConfidentValue::from_llm(Value::Text("pos".to_string()), 1.0),
    );
    let result = agent
        .dispatch("run", params)
        .await
        .expect("dispatch")
        .expect("handler result");
    assert_eq!(result.confidence, Some(0.7));
    let Value::Record(wrapper) = &result.value else {
        panic!("expected wrapper record, got {:?}", result.value);
    };
    assert!(matches!(
        &wrapper.get("_type").map(|v| &v.value),
        Some(Value::Text(t)) if t == "Row"
    ));
    let Value::Record(inner) = &wrapper.get("_value").expect("inner record").value else {
        panic!("expected inner record");
    };
    assert_eq!(inner.len(), 2);
    assert!(matches!(
        &inner.get("v").map(|v| &v.value),
        Some(Value::Text(s)) if s == "lab"
    ));
    assert!(matches!(
        &inner.get("_1").map(|v| &v.value),
        Some(Value::Text(s)) if s == "pos"
    ));
}
