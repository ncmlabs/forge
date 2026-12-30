// Confidence propagation for pure built-ins and pure function calls (#827):
// a computation is never surer than its arguments.

use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::resolver::PURE_BUILTINS;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::TaskExecutor;

fn mock_registry(response: &str) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default(response)),
    );
    Arc::new(registry)
}

async fn dispatch_handler(source: &str, params: HashMap<String, ConfidentValue>) -> ConfidentValue {
    dispatch_event(source, "run", params).await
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
        mock_registry("mock response"),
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

fn sure_text(text: &str) -> ConfidentValue {
    ConfidentValue::from_llm(Value::Text(text.to_string()), 1.0)
}

fn unsure_text(text: &str) -> ConfidentValue {
    ConfidentValue::from_llm(Value::Text(text.to_string()), 0.7)
}

struct BuiltinCase {
    param: &'static str,
    prelude: &'static str,
    expr: &'static str,
    input: &'static str,
    check: fn(&ConfidentValue),
}

fn builtin_case(name: &str) -> BuiltinCase {
    let check_number = |value: &ConfidentValue| match &value.value {
        Value::Number(n) => assert!((n - 42.0).abs() < f64::EPSILON),
        other => panic!("expected Number(42), got {other:?}"),
    };
    let check_text = |value: &ConfidentValue| match &value.value {
        Value::Text(s) => assert_eq!(s, "y"),
        other => panic!("expected Text(y), got {other:?}"),
    };
    let check_record = |value: &ConfidentValue| match &value.value {
        Value::Record(fields) => match fields.get("v").map(|f| &f.value) {
            Some(Value::Number(n)) => assert!((n - 1.0).abs() < f64::EPSILON),
            other => panic!("expected v: Number(1), got {other:?}"),
        },
        other => panic!("expected Record, got {other:?}"),
    };
    match name {
        "text.to_number" => BuiltinCase {
            param: "s: Text",
            prelude: "",
            expr: "text.to_number(s)",
            input: "42",
            check: check_number,
        },
        "text.replace" => BuiltinCase {
            param: "s: Text",
            prelude: "",
            expr: r#"text.replace(s, "x", "y")"#,
            input: "x",
            check: check_text,
        },
        "toml.parse" => BuiltinCase {
            param: "s: Text",
            prelude: "type Cfg\n  v: Number\n\n",
            expr: r#"toml.parse(s, "Cfg")"#,
            input: "v = 1",
            check: check_record,
        },
        "json.parse" => BuiltinCase {
            param: "s: Text",
            prelude: "type Cfg\n  v: Number\n\n",
            expr: r#"json.parse(s, "Cfg")"#,
            input: r#"{"v":1}"#,
            check: check_record,
        },
        other => panic!("add a test case for pure built-in `{other}`"),
    }
}

#[tokio::test]
async fn pure_builtins_are_capped_by_their_arguments() {
    for &name in PURE_BUILTINS {
        let case = builtin_case(name);
        let source = format!(
            "{}agent worker\n  on run({})\n    give {}\n",
            case.prelude, case.param, case.expr
        );

        let mut uncertain_params = HashMap::new();
        uncertain_params.insert("s".to_string(), unsure_text(case.input));
        let uncertain = dispatch_handler(&source, uncertain_params).await;
        assert!(
            uncertain.confidence <= 0.7,
            "{name}: 0.7 argument must cap the result at 0.7, got {}",
            uncertain.confidence
        );
        (case.check)(&uncertain);

        let mut sure_params = HashMap::new();
        sure_params.insert("s".to_string(), sure_text(case.input));
        let sure = dispatch_handler(&source, sure_params).await;
        assert_eq!(
            sure.confidence, 1.0,
            "{name}: 1.0 argument must keep confidence 1.0"
        );
        (case.check)(&sure);
    }
}

#[tokio::test]
async fn named_builtin_arguments_are_capped() {
    let source = r#"agent worker
  on run(s: Text, r: Text)
    give text.replace(s: s, needle: "x", replacement: r)
"#;
    let mut params = HashMap::new();
    params.insert("s".to_string(), sure_text("x"));
    params.insert("r".to_string(), unsure_text("y"));
    let result = dispatch_handler(source, params).await;
    assert_eq!(result.confidence, 0.7);
    assert!(matches!(&result.value, Value::Text(s) if s == "y"));
}

#[tokio::test]
async fn pure_call_is_capped_by_used_and_unused_arguments() {
    let source = r#"pure first
  needs a: Text, b: Text
  gives Text
  do
    give a

pure join
  needs a: Text, b: Text, c: Text
  gives Text
  do
    give "{a}-{b}-{c}"

agent worker
  on unused(a: Text, b: Text)
    give first(a, b)
  on used(a: Text, b: Text, c: Text)
    give join(a, b, c)
"#;
    let mut unused_params = HashMap::new();
    unused_params.insert("a".to_string(), sure_text("A"));
    unused_params.insert("b".to_string(), unsure_text("B"));
    let unused = dispatch_event(source, "unused", unused_params).await;
    assert_eq!(unused.confidence, 0.7);
    assert!(matches!(&unused.value, Value::Text(s) if s == "A"));

    let mut used_params = HashMap::new();
    used_params.insert("a".to_string(), sure_text("A"));
    used_params.insert("b".to_string(), unsure_text("B"));
    used_params.insert("c".to_string(), sure_text("C"));
    let used = dispatch_event(source, "used", used_params).await;
    assert_eq!(used.confidence, 0.7);
    assert!(matches!(&used.value, Value::Text(s) if s == "A-B-C"));
}

#[tokio::test]
async fn pure_call_propagates_unsure_confidence_through_nesting() {
    let source = r#"pure inner
  needs x: Text
  gives Text
  do
    give x

pure outer
  needs x: Text
  gives Text
  do
    give inner(x)

agent worker
  on run(x: Text)
    give outer(x)
"#;
    let mut unsure_params = HashMap::new();
    unsure_params.insert("x".to_string(), unsure_text("hello"));
    let unsure = dispatch_handler(source, unsure_params).await;
    assert_eq!(unsure.confidence, 0.7);
    assert!(matches!(&unsure.value, Value::Text(s) if s == "hello"));

    let mut sure_params = HashMap::new();
    sure_params.insert("x".to_string(), sure_text("hello"));
    let sure = dispatch_handler(source, sure_params).await;
    assert_eq!(sure.confidence, 1.0);
    assert!(matches!(&sure.value, Value::Text(s) if s == "hello"));
}

#[tokio::test]
async fn pure_call_keeps_zero_confidence_from_failed_json_parse() {
    let source = r#"type Cfg
  x: Text

pure parse_cfg
  needs s: Text
  gives Text
  do
    cfg = json.parse(s, "Cfg")
    when cfg.sure -> give "ok"
    else -> give cfg

agent worker
  on run(s: Text)
    give parse_cfg(s)
"#;
    let mut params = HashMap::new();
    params.insert("s".to_string(), sure_text("not json"));
    let result = dispatch_handler(source, params).await;
    assert_eq!(result.confidence, 0.0);
    let message = format!("{}", result.value);
    assert!(message.contains("json parse error"), "got: {message}");
}

#[tokio::test]
async fn reason_through_text_replace_takes_the_unsure_branch() {
    // Two hedging phrases: confidence 0.85 - 2 * 0.08 = 0.69 (< 0.8 sure).
    let response = "I think it is possibly Paris";
    let source = r#"use
  llm.reason
  text.replace

task ask
  gives Text
  do
    answer = reason "What is the capital of France?"
    cleaned = text.replace(answer, "I think ", "")
    when cleaned.sure -> give "SURE: {cleaned}"
    else -> give "UNSURE: {cleaned}"

fn main
  say ask()
"#;
    let program = forge::parser::parse(source).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(response), None);
    executor.run().await.expect("run");
    let outputs = executor.outputs();
    assert_eq!(outputs, vec!["UNSURE: it is possibly Paris"]);
}
