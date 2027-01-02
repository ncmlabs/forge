// Tests for text.to_number runtime semantics — issue #824.
//
// Unreadable text is a runtime error; `try ... or` restores an explicit
// default. Numbers follow FORGE's measureable-number syntax (optional sign,
// digits, fraction, exponent, surrounding white space) and reject NaN/inf.

use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::tracer::Tracer;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

async fn run(src: &str) -> Result<ConfidentValue, RuntimeError> {
    let program = forge::parser::parse(src).expect("parse should succeed");
    let executor = TaskExecutor::new(program, mock_registry(), None);
    executor.run().await
}

fn forge_literal(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

async fn parse_text(text: &str) -> Result<ConfidentValue, RuntimeError> {
    let literal = forge_literal(text);
    let src = format!("fn main\n  give text.to_number(\"{literal}\")\n");
    run(&src).await
}

fn number(value: &ConfidentValue) -> f64 {
    match &value.value {
        Value::Number(n) => *n,
        other => panic!("expected Number, got {other:?}"),
    }
}

#[tokio::test]
async fn parses_numbers_with_sign_fraction_exponent_and_whitespace() {
    let cases = [
        ("42", 42.0),
        ("+1", 1.0),
        ("-2.5", -2.5),
        (".5", 0.5),
        ("1.", 1.0),
        ("3.5e2", 350.0),
        ("1.5e-2", 0.015),
        ("  \t 42 \n ", 42.0),
    ];
    for (text, expected) in cases {
        let value = parse_text(text).await.unwrap_or_else(|e| {
            panic!("expected {text:?} to parse, got error: {e}");
        });
        assert_eq!(number(&value), expected, "text.to_number({text:?}) value");
        assert_eq!(value.confidence, Some(1.0));
    }
}

#[tokio::test]
async fn unreadable_text_is_a_runtime_error_with_function_and_text() {
    let cases = [
        "",
        "   ",
        "not-a-number",
        "NaN",
        "inf",
        "Infinity",
        "-infinity",
        "0x10",
        "1,000",
        "+inf",
        "-NaN",
        "1e",
        "1_000",
    ];
    for text in cases {
        let err = parse_text(text)
            .await
            .expect_err(&format!("expected {text:?} to fail"));
        assert!(
            matches!(err, RuntimeError::FlowError(_)),
            "{text:?}: expected FlowError, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("text.to_number"),
            "{text:?}: message must name text.to_number: {msg}"
        );
        assert!(
            msg.contains(&format!("'{text}'")),
            "{text:?}: message must show the text: {msg}"
        );
    }
}

#[tokio::test]
async fn long_text_is_shortened_on_a_character_boundary() {
    let long = "é🔥".repeat(100);
    let err = parse_text(&long).await.expect_err("long text must fail");
    let msg = err.to_string();
    assert!(msg.contains("text.to_number"), "got: {msg}");
    let start = msg.find('\'').expect("opening quote") + 1;
    let end = msg.rfind('\'').expect("closing quote");
    let shown = &msg[start..end];
    assert!(
        shown.ends_with('…'),
        "truncated text should end with an ellipsis: {shown:?}"
    );
    let prefix = shown.strip_suffix('…').expect("ellipsis suffix");
    assert_eq!(prefix.chars().count(), 80);
    assert!(long.starts_with(prefix));
}

#[tokio::test]
async fn zero_arguments_errors_and_extra_arguments_are_ignored_like_neighbours() {
    let err = run("fn main\n  give text.to_number()\n")
        .await
        .expect_err("zero arguments should fail on empty text");
    let msg = err.to_string();
    assert!(
        msg.contains("text.to_number: '' is not a number"),
        "got: {msg}"
    );

    let value = run("fn main\n  give text.to_number(\"42\", \"ignored\")\n")
        .await
        .expect("extra argument is ignored");
    assert_eq!(number(&value), 42.0);
}

#[tokio::test]
async fn try_or_preserves_an_explicit_default() {
    let fallback = run("fn main\n  give try text.to_number(\"bad\") or 0\n")
        .await
        .expect("fallback should catch the error");
    assert_eq!(number(&fallback), 0.0);

    let parsed = run("fn main\n  give try text.to_number(\"2.5\") or 0\n")
        .await
        .expect("valid text should parse");
    assert_eq!(number(&parsed), 2.5);
}

#[tokio::test]
async fn pure_propagates_the_error_and_task_catches_it() {
    // Without `try`, the pure error leaves the pure function and the task
    // calling it fails with the same runtime error.
    let err = run(r#"
pure parse_number
  needs s: Text
  gives Number
  do
    give text.to_number(s)

task unguarded
  needs s: Text
  gives Number
  do
    give parse_number(s)

fn main
  give unguarded("not-a-number")
"#)
    .await
    .expect_err("unguarded pure error must leave the function");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("text.to_number")),
        "unexpected error: {err:?}"
    );

    // The calling task handles it with `try ... or ...`.
    let caught = run(r#"
pure parse_number
  needs s: Text
  gives Number
  do
    give text.to_number(s)

task safe_parse
  needs s: Text
  gives Number
  do
    give try parse_number(s) or 0

fn main
  good = safe_parse("2.5")
  bad = safe_parse("not-a-number")
  give good + bad
"#)
    .await
    .expect("task catches the pure error");
    assert_eq!(number(&caught), 2.5);
}

#[tokio::test]
async fn uncaught_agent_handler_error_is_traced_like_other_runtime_errors() {
    let source = r#"
agent worker
  on start
    say text.to_number("not-a-number")
"#;
    let program = forge::parser::parse(source).expect("parse failed");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("no agent in program");
    let tracer = Tracer::with_capture();
    let agent = AgentProcess::new(
        agent_decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    );
    let err = agent
        .dispatch("start", HashMap::new())
        .await
        .expect_err("uncaught handler error must be returned");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("text.to_number")),
        "unexpected error: {err:?}"
    );
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, value)| {
            name == "HandlerCompleted"
                && value["agent"] == "worker"
                && value["handler"] == "start"
                && value["status"] == "error"
        }),
        "expected an error HandlerCompleted frame, got: {log:?}"
    );
}

#[tokio::test]
async fn result_keeps_the_confidence_of_unsure_text() {
    let source = r#"
agent worker
  on parse(s: Text)
    give text.to_number(s)
"#;
    let program = forge::parser::parse(source).expect("parse failed");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("no agent in program");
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
    let mut params = HashMap::new();
    params.insert(
        "s".to_string(),
        ConfidentValue::from_llm(Value::Text("42".to_string()), 0.7),
    );
    let result = agent
        .dispatch("parse", params)
        .await
        .expect("dispatch")
        .expect("handler result");
    assert_eq!(result.confidence, Some(0.7));
    assert_eq!(number(&result), 42.0);
}
