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
            matches!(uncertain.confidence, Some(c) if c <= 0.7),
            "{name}: 0.7 argument must cap the result at 0.7, got {:?}",
            uncertain.confidence
        );
        (case.check)(&uncertain);

        let mut sure_params = HashMap::new();
        sure_params.insert("s".to_string(), sure_text(case.input));
        let sure = dispatch_handler(&source, sure_params).await;
        assert_eq!(
            sure.confidence,
            Some(1.0),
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
    assert_eq!(result.confidence, Some(0.7));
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
    assert_eq!(unused.confidence, Some(0.7));
    assert!(matches!(&unused.value, Value::Text(s) if s == "A"));

    let mut used_params = HashMap::new();
    used_params.insert("a".to_string(), sure_text("A"));
    used_params.insert("b".to_string(), unsure_text("B"));
    used_params.insert("c".to_string(), sure_text("C"));
    let used = dispatch_event(source, "used", used_params).await;
    assert_eq!(used.confidence, Some(0.7));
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
    assert_eq!(unsure.confidence, Some(0.7));
    assert!(matches!(&unsure.value, Value::Text(s) if s == "hello"));

    let mut sure_params = HashMap::new();
    sure_params.insert("x".to_string(), sure_text("hello"));
    let sure = dispatch_handler(source, sure_params).await;
    assert_eq!(sure.confidence, Some(1.0));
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
    assert_eq!(result.confidence, Some(0.0));
    let message = format!("{}", result.value);
    assert!(message.contains("json parse error"), "got: {message}");
}

#[tokio::test]
async fn reason_through_text_replace_takes_the_unsure_branch() {
    // Explicit mock confidence 0.69 (< 0.8 sure); the old hedge heuristic is
    // gone from model answers (#814).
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
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(
            MockProvider::new("mock")
                .with_default(response)
                .with_confidence(0.69),
        ),
    );
    let executor = TaskExecutor::new(program, Arc::new(registry), None);
    executor.run().await.expect("run");
    let outputs = executor.outputs();
    assert_eq!(outputs, vec!["UNSURE: it is possibly Paris"]);
}

fn assert_capped(value: &ConfidentValue, expected: f32, context: &str) {
    assert!(
        value
            .confidence
            .map(|c| (c - expected).abs() < 1e-6)
            .unwrap_or(false),
        "{context}: expected confidence {expected}, got {:?}",
        value.confidence
    );
}

fn assert_nested_capped(value: &ConfidentValue, max: f32, context: &str) {
    assert!(
        matches!(value.confidence, Some(c) if c <= max + 1e-6),
        "{context}: confidence {:?} exceeds {max}",
        value.confidence
    );
    match &value.value {
        Value::List(items) | Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                assert_nested_capped(item, max, &format!("{context}[{i}]"));
            }
        }
        Value::Record(fields) => {
            for (name, field) in fields {
                assert_nested_capped(field, max, &format!("{context}.{name}"));
            }
        }
        Value::Text(_) | Value::Number(_) | Value::Bool(_) | Value::Unit => {}
    }
}

fn text_receiver(confidence: f32) -> ConfidentValue {
    ConfidentValue::from_llm(Value::Text(" a,b ".to_string()), confidence)
}

fn array_receiver(confidence: f32) -> ConfidentValue {
    ConfidentValue::from_llm(
        Value::Array(vec![
            ConfidentValue::deterministic(Value::Text("a".to_string())),
            ConfidentValue::deterministic(Value::Text("b".to_string())),
        ]),
        confidence,
    )
}

#[tokio::test]
async fn value_methods_and_properties_are_capped_by_their_receiver() {
    struct Case {
        name: &'static str,
        key: &'static str,
        param: &'static str,
        input: fn(f32) -> ConfidentValue,
        expr: &'static str,
        expected: &'static str,
    }

    let cases = [
        Case {
            name: "lower",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.lower()",
            expected: " a,b ",
        },
        Case {
            name: "upper",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.upper()",
            expected: " A,B ",
        },
        Case {
            name: "trim",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.trim()",
            expected: "a,b",
        },
        Case {
            name: "len method",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.len()",
            expected: "5",
        },
        Case {
            name: "count method",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.count()",
            expected: "5",
        },
        Case {
            name: "len property",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.len",
            expected: "5",
        },
        Case {
            name: "length property",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: "s.length",
            expected: "5",
        },
        Case {
            name: "contains",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: r#"s.contains("a")"#,
            expected: "true",
        },
        Case {
            name: "any",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: r#"s.any("a")"#,
            expected: "true",
        },
        Case {
            name: "split",
            key: "s",
            param: "s: Text",
            input: text_receiver,
            expr: r#"s.split(",")"#,
            expected: "[ a, b ]",
        },
        Case {
            name: "array len",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.len()",
            expected: "2",
        },
        Case {
            name: "array count",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.count()",
            expected: "2",
        },
        Case {
            name: "array len property",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.len",
            expected: "2",
        },
        Case {
            name: "array length property",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.length",
            expected: "2",
        },
        Case {
            name: "array count property",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.count",
            expected: "2",
        },
        Case {
            name: "array contains",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: r#"arr.contains("a")"#,
            expected: "true",
        },
        Case {
            name: "array any",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: r#"arr.any("a")"#,
            expected: "true",
        },
        Case {
            name: "array none",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: r#"arr.none("z")"#,
            expected: "true",
        },
        Case {
            name: "all_same method",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.all_same()",
            expected: "false",
        },
        Case {
            name: "all_same property",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: "arr.all_same",
            expected: "false",
        },
        Case {
            name: "join",
            key: "arr",
            param: "arr: Text[]",
            input: array_receiver,
            expr: r#"arr.join("-")"#,
            expected: "a-b",
        },
    ];

    for case in cases {
        for confidence in [0.7_f32, 1.0_f32] {
            let source = format!(
                "agent worker\n  on run({})\n    give {}\n",
                case.param, case.expr
            );
            let mut params = HashMap::new();
            params.insert(case.key.to_string(), (case.input)(confidence));
            let result = dispatch_handler(&source, params).await;
            assert_eq!(
                format!("{}", result.value),
                case.expected,
                "{}: wrong value",
                case.name
            );
            assert_capped(&result, confidence, case.name);
            assert_nested_capped(&result, confidence, case.name);
        }
    }
}

#[tokio::test]
async fn value_methods_are_capped_by_unsure_arguments() {
    let cases: Vec<(
        &'static str,
        &'static str,
        &'static str,
        ConfidentValue,
        &'static str,
        &'static str,
    )> = vec![
        (
            "split",
            "s: Text, arg: Text",
            "s",
            sure_text(" a,b "),
            ",",
            r#"s.split(arg)"#,
        ),
        (
            "contains",
            "s: Text, arg: Text",
            "s",
            sure_text(" a,b "),
            "a",
            r#"s.contains(arg)"#,
        ),
        (
            "join",
            "arr: Text[], arg: Text",
            "arr",
            array_receiver(1.0),
            "-",
            r#"arr.join(arg)"#,
        ),
        (
            "none",
            "arr: Text[], arg: Text",
            "arr",
            array_receiver(1.0),
            "z",
            r#"arr.none(arg)"#,
        ),
    ];

    for (name, param, receiver_key, receiver, argument, expr) in cases {
        let source = format!("agent worker\n  on run({param})\n    give {expr}\n");
        let mut params = HashMap::new();
        params.insert(receiver_key.to_string(), receiver.clone());
        params.insert("arg".to_string(), unsure_text(argument));
        let result = dispatch_handler(&source, params).await;
        assert_capped(&result, 0.7, name);
        assert_nested_capped(&result, 0.7, name);

        let mut sure_params = HashMap::new();
        sure_params.insert(receiver_key.to_string(), receiver);
        sure_params.insert("arg".to_string(), sure_text(argument));
        let sure_result = dispatch_handler(&source, sure_params).await;
        assert_capped(&sure_result, 1.0, name);
        assert_nested_capped(&sure_result, 1.0, name);
    }
}

#[tokio::test]
async fn fields_elements_first_and_for_cap_from_containers() {
    let source = r#"type Inner
  label: Text

type Cfg
  name: Text
  tags: Text[]
  inner: Inner

pure parsed
  needs s: Text
  gives Cfg
  do
    give json.parse(s, "Cfg")

pure words
  needs s: Text
  gives Text[]
  do
    give s.split(",")

agent worker
  on field(s: Text)
    give json.parse(s, "Cfg").name
  on nested_field(s: Text)
    give json.parse(s, "Cfg").inner.label
  on tags_index(s: Text)
    give json.parse(s, "Cfg").tags[0]
  on pure_field(s: Text)
    give parsed(s).name
  on pure_nested_field(s: Text)
    give parsed(s).inner.label
  on pure_index(s: Text)
    give words(s)[0]
  on pure_first_property(s: Text)
    give words(s).first
  on pure_first_method(s: Text)
    give words(s).first()
  on parse_first(s: Text)
    give json.parse(s, "Cfg").tags.first
  on split_index(s: Text)
    give s.split(",")[0]
  on split_first_property(s: Text)
    give s.split(",").first
  on split_first_method(s: Text)
    give s.split(",").first()
  on split_for(s: Text)
    items = s.split(",")
    for w in items
      give w
  on pure_for(s: Text)
    items = words(s)
    for w in items
      give w
  on parse_for(s: Text)
    items = json.parse(s, "Cfg").tags
    for w in items
      give w
"#;
    let json = r#"{"name":"Alice","tags":["red","blue"],"inner":{"label":"x"}}"#;
    let split_text = "red,blue";
    let events = [
        ("field", json),
        ("nested_field", json),
        ("tags_index", json),
        ("pure_field", json),
        ("pure_nested_field", json),
        ("pure_index", split_text),
        ("pure_first_property", split_text),
        ("pure_first_method", split_text),
        ("parse_first", json),
        ("split_index", split_text),
        ("split_first_property", split_text),
        ("split_first_method", split_text),
        ("split_for", split_text),
        ("pure_for", split_text),
        ("parse_for", json),
    ];
    for (event, text) in events {
        for confidence in [0.7_f32, 1.0_f32] {
            let mut params = HashMap::new();
            params.insert(
                "s".to_string(),
                ConfidentValue::from_llm(Value::Text(text.to_string()), confidence),
            );
            let result = dispatch_event(source, event, params).await;
            assert_capped(&result, confidence, event);
            assert_nested_capped(&result, confidence, event);
        }
    }
}

#[tokio::test]
async fn record_constructor_caps_wrapper_and_keeps_part_confidence() {
    let source = r#"type Cfg
  sure: Text
  unsure: Text

agent worker
  on mixed(a: Text)
    give Cfg(sure: "sure", unsure: a)
  on sure(a: Text)
    give Cfg(sure: a, unsure: "unsure")
"#;
    let mut params = HashMap::new();
    params.insert("a".to_string(), unsure_text("tail"));
    let mixed = dispatch_event(source, "mixed", params).await;
    assert_capped(&mixed, 0.7, "mixed record wrapper");
    let Value::Record(wrapper) = &mixed.value else {
        panic!("expected Record, got {:?}", mixed.value);
    };
    let Value::Record(fields) = &wrapper["_value"].value else {
        panic!("expected inner Record, got {:?}", wrapper["_value"].value);
    };
    assert_capped(&fields["sure"], 1.0, "mixed record sure field");
    assert_capped(&fields["unsure"], 0.7, "mixed record unsure field");

    let mut sure_params = HashMap::new();
    sure_params.insert("a".to_string(), sure_text("sure"));
    let all_sure = dispatch_event(source, "sure", sure_params).await;
    assert_capped(&all_sure, 1.0, "sure record wrapper");
    let Value::Record(wrapper) = &all_sure.value else {
        panic!("expected Record, got {:?}", all_sure.value);
    };
    let Value::Record(fields) = &wrapper["_value"].value else {
        panic!("expected inner Record, got {:?}", wrapper["_value"].value);
    };
    assert_capped(&fields["sure"], 1.0, "sure record field");
    assert_capped(&fields["unsure"], 1.0, "sure record other field");
}

#[tokio::test]
async fn mixed_array_keeps_the_sure_element() {
    let source = r#"agent worker
  on run(a: Text)
    items = ["sure", a]
    give items
"#;
    let mut params = HashMap::new();
    params.insert("a".to_string(), unsure_text("tail"));
    let result = dispatch_handler(source, params).await;
    assert_capped(&result, 0.7, "mixed array wrapper");
    let Value::Array(items) = &result.value else {
        panic!("expected Array, got {:?}", result.value);
    };
    assert_capped(&items[0], 1.0, "mixed array sure element");
    assert_capped(&items[1], 0.7, "mixed array unsure element");

    for access in ["items[0]", "items.first", "items.first()"] {
        let source = source.replace("give items", &format!("give {access}"));
        let mut params = HashMap::new();
        params.insert("a".to_string(), unsure_text("tail"));
        let first = dispatch_handler(&source, params).await;
        assert_capped(&first, 1.0, access);
    }

    let mut sure_params = HashMap::new();
    sure_params.insert("a".to_string(), sure_text("tail"));
    let all_sure = dispatch_handler(source, sure_params).await;
    assert_capped(&all_sure, 1.0, "sure array wrapper");
}

#[tokio::test]
async fn nested_record_in_array_is_capped() {
    let source = r#"type Inner
  label: Text

type Outer
  inner: Inner

pure wrap
  needs s: Text
  gives Outer[]
  do
    give [json.parse(s, "Outer")]

agent worker
  on run(s: Text)
    give wrap(s)
"#;
    let json = r#"{"inner":{"label":"x"}}"#;
    for confidence in [0.7_f32, 1.0_f32] {
        let mut params = HashMap::new();
        params.insert(
            "s".to_string(),
            ConfidentValue::from_llm(Value::Text(json.to_string()), confidence),
        );
        let result = dispatch_handler(source, params).await;
        assert_capped(&result, confidence, "array wrapper");
        assert_nested_capped(&result, confidence, "array wrapper");
        let Value::Array(items) = &result.value else {
            panic!("expected Array, got {:?}", result.value);
        };
        assert_capped(&items[0], confidence, "array record");
        let Value::Record(outer) = &items[0].value else {
            panic!("expected Record, got {:?}", items[0].value);
        };
        assert_capped(&outer["inner"], confidence, "array record inner");
        let Value::Record(inner) = &outer["inner"].value else {
            panic!("expected inner Record, got {:?}", outer["inner"].value);
        };
        assert_capped(&inner["label"], confidence, "array record inner label");
    }
}

#[tokio::test]
async fn templates_comparison_and_not_are_capped() {
    let source = r#"agent worker
  on template(a: Text)
    give "{a}"
  on comparison(a: Text)
    give a == "red"
  on negated(a: Text)
    give not (a == "red")
"#;
    for confidence in [0.7_f32, 1.0_f32] {
        for (event, expected) in [
            ("template", "red"),
            ("comparison", "true"),
            ("negated", "false"),
        ] {
            let mut params = HashMap::new();
            params.insert(
                "a".to_string(),
                ConfidentValue::from_llm(Value::Text("red".to_string()), confidence),
            );
            let result = dispatch_event(source, event, params).await;
            assert_eq!(format!("{}", result.value), expected, "{event}");
            assert_capped(&result, confidence, event);
        }
    }
}

#[tokio::test]
async fn first_of_an_empty_unsure_list_is_unsure() {
    for access in ["arr.first", "arr.first()"] {
        let source = format!("agent worker\n  on run(arr: Text[])\n    give {access}\n");
        let mut params = HashMap::new();
        params.insert(
            "arr".to_string(),
            ConfidentValue::from_llm(Value::Array(Vec::new()), 0.7),
        );
        let first = dispatch_handler(&source, params).await;
        assert_capped(&first, 0.7, access);
    }
}
