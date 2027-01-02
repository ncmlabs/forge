// Record text conversion is deterministic — issue #764.

use std::collections::HashMap;
use std::sync::Arc;

use forge::llm::registry::ProviderRegistry;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::memory::AgentMemory;

async fn run_program(source: &str) -> Vec<String> {
    let program = forge::parser::parse(source).expect("parse");
    let config = forge::config::ForgeConfig::default_mock_config();
    let registry = Arc::new(ProviderRegistry::from_config(config).expect("registry"));
    let executor = TaskExecutor::new(program, registry, None).with_stdout_echo(false);
    executor.run().await.expect("run");
    executor.outputs()
}

fn record_with_eight_fields(values: &[&str; 8]) -> Value {
    let names = ["h", "c", "a", "f", "b", "g", "d", "e"];
    let mut fields = HashMap::new();
    for name in names {
        let index = (name.as_bytes()[0] - b'a') as usize;
        fields.insert(
            name.to_string(),
            ConfidentValue::deterministic(Value::Text(values[index].to_string())),
        );
    }
    Value::Record(fields)
}

fn assert_keys_in_order(json: &str, expected: &[&str]) {
    let mut last = 0;
    for name in expected {
        let needle = format!("\"{name}\":");
        let pos = json
            .find(&needle)
            .unwrap_or_else(|| panic!("missing key {name} in {json}"));
        assert!(pos >= last, "key {name} out of order in {json}");
        last = pos;
    }
}

fn memory_with_eight_fields() -> AgentMemory {
    let mut memory = AgentMemory::empty();
    let entries = [
        ("hotel", "H"),
        ("alpha", "A"),
        ("golf", "G"),
        ("bravo", "B"),
        ("foxtrot", "F"),
        ("charlie", "C"),
        ("echo", "E"),
        ("delta", "D"),
    ];
    for (name, value) in entries {
        memory.set(
            name,
            ConfidentValue::deterministic(Value::Text(value.to_string())),
        );
    }
    memory
}

#[tokio::test]
async fn issue_program_prints_record_fields_in_name_order() {
    let source = r#"type Rec
  a: Text
  b: Text
  c: Text
  d: Text
  e: Text
  f: Text
  g: Text
  h: Text

task show
  gives Text
  do
    r = Rec(a: "A", b: "B", c: "C", d: "D", e: "E", f: "F", g: "G", h: "H")
    give "{r}"

fn main
  say show()
"#;
    assert_eq!(
        run_program(source).await,
        vec!["Rec\nA\nB\nC\nD\nE\nF\nG\nH"]
    );
}

#[tokio::test]
async fn nested_records_print_fields_in_name_order() {
    let source = r#"type Inner
  a: Text
  b: Text
  c: Text
  d: Text
  e: Text
  f: Text
  g: Text
  h: Text

type Outer
  a: Text
  b: Text
  c: Text
  d: Text
  e: Text
  f: Text
  g: Text
  h: Inner

fn main
  inner = Inner(a: "a", b: "b", c: "c", d: "d", e: "e", f: "f", g: "g", h: "h")
  outer = Outer(a: "A", b: "B", c: "C", d: "D", e: "E", f: "F", g: "G", h: inner)
  say "{outer}"
"#;
    assert_eq!(
        run_program(source).await,
        vec!["Outer\nA\nB\nC\nD\nE\nF\nG\nInner\na\nb\nc\nd\ne\nf\ng\nh"]
    );
}

#[tokio::test]
async fn records_in_array_print_fields_in_name_order() {
    let source = r#"type Rec
  a: Text
  b: Text
  c: Text
  d: Text
  e: Text
  f: Text
  g: Text
  h: Text

fn main
  first = Rec(a: "A", b: "B", c: "C", d: "D", e: "E", f: "F", g: "G", h: "H")
  second = Rec(a: "a", b: "b", c: "c", d: "d", e: "e", f: "f", g: "g", h: "h")
  say [first, second]
"#;
    assert_eq!(
        run_program(source).await,
        vec!["[Rec\nA\nB\nC\nD\nE\nF\nG\nH, Rec\na\nb\nc\nd\ne\nf\ng\nh]"]
    );
}

#[test]
fn single_field_record_still_prints_only_its_value() {
    let mut fields = HashMap::new();
    fields.insert(
        "only".to_string(),
        ConfidentValue::deterministic(Value::Text("solo".to_string())),
    );
    assert_eq!(format!("{}", Value::Record(fields)), "solo");
}

#[test]
fn list_of_records_is_ordered() {
    let records = Value::List(vec![
        ConfidentValue::deterministic(record_with_eight_fields(&[
            "A", "B", "C", "D", "E", "F", "G", "H",
        ])),
        ConfidentValue::deterministic(record_with_eight_fields(&[
            "a", "b", "c", "d", "e", "f", "g", "h",
        ])),
    ]);
    assert_eq!(
        format!("{records}"),
        "[A\nB\nC\nD\nE\nF\nG\nH, a\nb\nc\nd\ne\nf\ng\nh]"
    );
}

#[test]
fn cli_json_value_object_keys_are_sorted() {
    let record = record_with_eight_fields(&["A", "B", "C", "D", "E", "F", "G", "H"]);
    let json = serde_json::to_string(&forge::cli_output::value_json(&record)).expect("json");
    assert_keys_in_order(&json, &["a", "b", "c", "d", "e", "f", "g", "h"]);
}

#[test]
fn value_serialization_sorts_record_fields() {
    let record = record_with_eight_fields(&["A", "B", "C", "D", "E", "F", "G", "H"]);
    let json = serde_json::to_string(&record).expect("json");
    assert_keys_in_order(&json, &["a", "b", "c", "d", "e", "f", "g", "h"]);
}

#[test]
fn memory_context_string_orders_fields_by_name() {
    let memory = memory_with_eight_fields();
    assert_eq!(
        memory.to_context_string(1000),
        "alpha: A, bravo: B, charlie: C, delta: D, echo: E, foxtrot: F, golf: G, hotel: H"
    );
}

#[test]
fn memory_field_names_are_sorted() {
    let memory = memory_with_eight_fields();
    assert_eq!(
        memory.field_names(),
        vec!["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"]
    );
}

#[test]
fn memory_json_orders_fields_by_name() {
    let memory = memory_with_eight_fields();
    let json = memory.to_json().expect("json");
    assert_keys_in_order(
        &json,
        &[
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
        ],
    );
}
