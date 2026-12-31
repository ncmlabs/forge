// Confidence of learned knowledge (#849): `learn` stores the confidence of
// the value it stores and reading an entry back is never more certain than it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::portability::{
    build_package, inspect_package, load_package, prepare_imported_entries, verify_integrity,
    AgentSchema,
};
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::knowledge_store::{KnowledgeEntry, KnowledgeSource, KnowledgeStore};
use forge::types::ConfidenceSource;
use tempfile::TempDir;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("ok")),
    );
    Arc::new(registry)
}

async fn dispatch_event_result(
    source: &str,
    event: &str,
    params: HashMap<String, ConfidentValue>,
) -> Result<Option<ConfidentValue>, RuntimeError> {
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
    agent.dispatch(event, params).await
}

async fn dispatch_event(
    source: &str,
    event: &str,
    params: HashMap<String, ConfidentValue>,
) -> ConfidentValue {
    dispatch_event_result(source, event, params)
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

fn text_params(pairs: &[(&str, &str, Option<f32>)]) -> HashMap<String, ConfidentValue> {
    pairs
        .iter()
        .map(|(name, text, confidence)| (name.to_string(), text_param(text, *confidence)))
        .collect()
}

fn store_path(tmp: &TempDir, name: &str) -> (PathBuf, String) {
    let dir = tmp.path().join(name);
    let path = dir.to_string_lossy().replace('\\', "/");
    (dir, path)
}

fn open_store(path: &str) -> KnowledgeStore {
    KnowledgeStore::new(path, Some(100), None).unwrap()
}

fn find_entry<'a>(entries: &'a [KnowledgeEntry], marker: &str) -> &'a KnowledgeEntry {
    entries
        .iter()
        .find(|entry| entry.content.contains(marker))
        .unwrap_or_else(|| {
            panic!(
                "no entry containing {marker:?} in {:?}",
                entries
                    .iter()
                    .map(|entry| entry.content.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn entry_id(store: &KnowledgeStore, marker: &str) -> String {
    let entries = store.export_entries();
    find_entry(&entries, marker).id.clone()
}

fn list_items(value: &ConfidentValue) -> Vec<&ConfidentValue> {
    match &value.value {
        Value::List(items) => items.iter().collect(),
        other => panic!("expected a list, got {other:?}"),
    }
}

fn record_field<'a>(record: &'a ConfidentValue, field: &str) -> &'a ConfidentValue {
    let Value::Record(fields) = &record.value else {
        panic!("expected a record, got {:?}", record.value);
    };
    fields
        .get(field)
        .unwrap_or_else(|| panic!("missing field `{field}` in {:?}", record.value))
}

fn record_text<'a>(record: &'a ConfidentValue, field: &str) -> &'a str {
    match &record_field(record, field).value {
        Value::Text(text) => text,
        other => panic!("field `{field}` is not Text: {other:?}"),
    }
}

fn assert_conf_eq(actual: Option<f32>, expected: Option<f32>) {
    match (actual, expected) {
        (Some(a), Some(e)) => {
            assert!((a - e).abs() < 1e-6, "expected confidence {e}, got {a}")
        }
        (a, e) => assert_eq!(a, e),
    }
}

fn assert_num_json(field: &ConfidentValue, expected: f32) {
    match &field.value {
        Value::Number(n) => assert!(
            (*n as f32 - expected).abs() < 1e-6,
            "expected number {expected}, got {n}"
        ),
        other => panic!("expected Number, got {other:?}"),
    }
}

fn knowledge_entry(content: &str, confidence: Option<f32>) -> KnowledgeEntry {
    KnowledgeEntry {
        id: uuid::Uuid::new_v4().to_string(),
        content: content.to_string(),
        source: KnowledgeSource::Direct,
        confidence,
        category: None,
        superseded_by: None,
        project_id: None,
        created_at: chrono::Utc::now(),
        last_accessed: chrono::Utc::now(),
        access_count: 0,
        success_associations: 0,
    }
}

fn run_forge(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    cmd.output().expect("run forge binary")
}

fn parse_json(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"))
}

#[tokio::test]
async fn answer_that_is_not_sure_is_learned_and_read_back_not_sure() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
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
    params.insert("answer".to_string(), text_param("marker fact", Some(0.7)));
    let result = dispatch_event(&source, "remember", params).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "an answer learned with 0.7 must be recalled unsure, got: {:?}",
        result.value
    );
    assert_eq!(result.confidence, Some(0.7));
}

#[tokio::test]
async fn direct_learn_keeps_known_and_unknown_confidence() {
    let tmp = TempDir::new().unwrap();
    let (store_dir, store) = store_path(&tmp, "store");
    let source = format!(
        r#"agent learner
  knowledge store: "{store}"
  on remember(answer: Text)
    learn answer
    prior = recall "marker"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
  on remember_template(answer: Text)
    learn "marker template {{answer}}"
    prior = recall "template"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
  on literal
    learn "marker literal fact"
    prior = recall "literal"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
"#
    );

    let result = dispatch_event(
        &source,
        "remember",
        text_params(&[("answer", "marker fact", Some(0.7))]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.7));

    let result = dispatch_event(
        &source,
        "remember_template",
        text_params(&[("answer", "templated", Some(0.6))]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.6));

    let result = dispatch_event(&source, "literal", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("SURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(1.0));

    let unknown_result = dispatch_event(
        &source,
        "remember",
        text_params(&[("answer", "marker newunknown fact", None)]),
    )
    .await;
    assert!(
        matches!(&unknown_result.value, Value::Text(text) if text.starts_with("ELSE:")),
        "unknown confidence must take the else branch, got: {:?}",
        unknown_result.value
    );
    assert!(unknown_result.confidence.is_none());
    assert!(!unknown_result.sure());

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 4);
    assert_conf_eq(find_entry(&entries, "marker fact").confidence, Some(0.7));
    assert_conf_eq(
        find_entry(&entries, "marker template").confidence,
        Some(0.6),
    );
    assert_conf_eq(
        find_entry(&entries, "marker literal fact").confidence,
        Some(1.0),
    );
    let unknown_entry = find_entry(&entries, "marker newunknown fact");
    assert!(unknown_entry.confidence.is_none());
    assert!(matches!(unknown_entry.source, KnowledgeSource::Direct));

    let known_id = entry_id(&reloaded, "marker fact");
    let opened = reloaded.open(&known_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.7));
    assert!(matches!(
        opened.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 0.7).abs() < 1e-6
    ));

    let unknown_id = entry_id(&reloaded, "marker newunknown fact");
    let opened = reloaded.open(&unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));

    let listed = reloaded.list("marker", 10);
    assert_eq!(list_items(&listed).len(), 4);
    assert!(listed.confidence.is_none());
    assert!(matches!(listed.source, ConfidenceSource::Unknown));
    for record in list_items(&listed) {
        assert!(record.confidence.is_none());
        if record_text(record, "id") == known_id {
            let field = record_field(record, "confidence");
            assert_num_json(field, 0.7);
            assert_eq!(field.confidence, Some(1.0));
        } else if record_text(record, "id") == unknown_id {
            let field = record_field(record, "confidence");
            assert!(matches!(field.value, Value::Unit));
            assert!(field.confidence.is_none());
            assert!(matches!(field.source, ConfidenceSource::Unknown));
            assert_eq!(format!("{}", field.value), "()");
            assert_eq!(
                forge::cli_output::value_json(&field.value),
                serde_json::Value::Null
            );
        }
    }

    let raw = std::fs::read_to_string(store_dir.join("knowledge.json")).unwrap();
    let raw_entries: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
    let raw_unknown = raw_entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content.contains("marker newunknown fact"))
        })
        .expect("unknown entry persisted");
    assert!(raw_unknown["confidence"].is_null());
    let raw_known = raw_entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content == "marker fact")
        })
        .expect("known entry persisted");
    assert!((raw_known["confidence"].as_f64().unwrap() - 0.7).abs() < 1e-6);
}

#[tokio::test]
async fn document_learning_stays_certain() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let doc_file = tmp.path().join("doc.md");
    std::fs::write(&doc_file, "documentmarker fact about files").unwrap();
    let doc_path = doc_file.to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"agent learner
  knowledge store: "{store}"
  on remember(path: Text)
    learn from document(path)
    prior = recall "documentmarker"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
"#
    );

    let result = dispatch_event(
        &source,
        "remember",
        text_params(&[("path", &doc_path, Some(0.2))]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("SURE:")),
        "document learning must stay sure, got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(1.0));

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_conf_eq(entry.confidence, Some(1.0));
    match &entry.source {
        KnowledgeSource::Document { path } => assert_eq!(path, &doc_path),
        other => panic!("expected Document source, got {other:?}"),
    }
    let id = entry.id.clone();
    let opened = reloaded.open(&id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(1.0));
    assert!(matches!(
        opened.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 1.0).abs() < 1e-6
    ));
}

#[tokio::test]
async fn interaction_learning_uses_answer_or_stated_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let source = format!(
        r#"agent interaction_learner
  knowledge store: "{store}"
  on remember(question: Text, answer: Text, query: Text)
    learn from interaction(question, answer)
    prior = recall query
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
  on remember_up(question: Text, answer: Text)
    learn from interaction(question, answer, 0.9)
    prior = recall "statedup"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
  on remember_down(question: Text, answer: Text)
    learn from interaction(question, answer, 0.6)
    prior = recall "stateddown"
    when prior.sure -> give "SURE:{{prior}}"
    when prior.unsure -> give "UNSURE:{{prior}}"
    else -> give "ELSE:{{prior}}"
  on remember_bad(question: Text, answer: Text)
    learn from interaction(question, answer, "high")
    give "NOERROR"
"#
    );

    let result = dispatch_event(
        &source,
        "remember",
        text_params(&[
            ("question", "question twoargknown", Some(1.0)),
            ("answer", "twoargknown answer", Some(0.6)),
            ("query", "twoargknown", Some(1.0)),
        ]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.6));

    let result = dispatch_event(
        &source,
        "remember",
        text_params(&[
            ("question", "question twoargunknown", Some(1.0)),
            ("answer", "twoargunknown answer", None),
            ("query", "twoargunknown", Some(1.0)),
        ]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("ELSE:")),
        "unknown answer confidence must take the else branch, got: {:?}",
        result.value
    );
    assert!(result.confidence.is_none());

    let result = dispatch_event(
        &source,
        "remember_up",
        text_params(&[
            ("question", "question statedup", Some(1.0)),
            ("answer", "statedup answer", Some(0.2)),
        ]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("SURE:")),
        "stated 0.9 must win over answer 0.2, got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.9));

    let result = dispatch_event(
        &source,
        "remember_down",
        text_params(&[
            ("question", "question stateddown", Some(1.0)),
            ("answer", "stateddown answer", Some(0.95)),
        ]),
    )
    .await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("UNSURE:")),
        "stated 0.6 must win over answer 0.95, got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.6));

    let err = dispatch_event_result(
        &source,
        "remember_bad",
        text_params(&[
            ("question", "question badthird", Some(1.0)),
            ("answer", "badthird answer", Some(0.9)),
        ]),
    )
    .await
    .expect_err("a non-number third argument must be rejected");
    assert!(
        matches!(
            &err,
            RuntimeError::TypeError { expected, got }
                if expected == "Number" && got == "Text"
        ),
        "expected TypeError(Number, Text), got: {err:?}"
    );

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 4);
    assert!(entries
        .iter()
        .all(|entry| !entry.content.contains("badthird")));
    for (marker, expected_confidence) in [
        ("twoargknown", Some(0.6)),
        ("twoargunknown", None),
        ("statedup", Some(0.9)),
        ("stateddown", Some(0.6)),
    ] {
        let entry = find_entry(&entries, marker);
        assert_conf_eq(entry.confidence, expected_confidence);
        match &entry.source {
            KnowledgeSource::Interaction {
                question,
                answer,
                confidence,
            } => {
                assert!(question.contains(marker), "question: {question}");
                assert!(answer.contains(marker), "answer: {answer}");
                assert_conf_eq(*confidence, expected_confidence);
            }
            other => panic!("expected Interaction source, got {other:?}"),
        }
    }

    let up_id = entry_id(&reloaded, "statedup");
    let opened = reloaded.open(&up_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.9));
    let unknown_id = entry_id(&reloaded, "twoargunknown");
    let opened = reloaded.open(&unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));
}

#[test]
fn recall_list_and_open_never_exceed_stored_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    store
        .learn_direct_with_confidence("alpha alpha known fact", None, Some(0.9))
        .unwrap();
    store
        .learn_direct_with_confidence("alpha other fact", None, Some(0.6))
        .unwrap();
    store
        .learn_direct_with_confidence("beta zero fact", None, Some(0.0))
        .unwrap();
    store
        .learn_direct_with_confidence("alpha gamma unknown fact", None, None)
        .unwrap();

    let known1_id = entry_id(&store, "alpha alpha known fact");
    let known2_id = entry_id(&store, "alpha other fact");
    let zero_id = entry_id(&store, "beta zero fact");
    let unknown_id = entry_id(&store, "alpha gamma unknown fact");

    let one = store.list("alpha", 1);
    assert_conf_eq(one.confidence, Some(0.9));
    assert!(matches!(
        one.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 0.9).abs() < 1e-6
    ));
    let records = list_items(&one);
    assert_eq!(records.len(), 1);
    assert_eq!(record_text(records[0], "id"), known1_id);
    assert_conf_eq(records[0].confidence, Some(0.9));
    assert_num_json(record_field(records[0], "confidence"), 0.9);

    let two = store.list("alpha", 2);
    assert_conf_eq(two.confidence, Some(0.6));
    let records = list_items(&two);
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|record| record.confidence == Some(0.6)));
    for record in &records {
        match record_text(record, "id") {
            id if id == known1_id => assert_num_json(record_field(record, "confidence"), 0.9),
            id if id == known2_id => assert_num_json(record_field(record, "confidence"), 0.6),
            other => panic!("unexpected record id {other}"),
        }
    }

    let three = store.list("alpha", 3);
    assert_eq!(list_items(&three).len(), 3);
    assert!(three.confidence.is_none());
    assert!(matches!(three.source, ConfidenceSource::Unknown));
    let records = list_items(&three);
    assert!(records.iter().all(|record| record.confidence.is_none()));
    let unknown_record = records
        .iter()
        .find(|record| record_text(record, "id") == unknown_id)
        .expect("unknown record listed");
    assert!(!unknown_record.sure());
    let field = record_field(unknown_record, "confidence");
    assert!(matches!(field.value, Value::Unit));
    assert!(field.confidence.is_none());
    assert!(matches!(field.source, ConfidenceSource::Unknown));
    assert_eq!(format!("{}", field.value), "()");
    assert_eq!(
        forge::cli_output::value_json(&field.value),
        serde_json::Value::Null
    );

    let only_unknown = store.list("gamma", 10);
    assert_eq!(list_items(&only_unknown).len(), 1);
    assert!(only_unknown.confidence.is_none());
    assert!(matches!(only_unknown.source, ConfidenceSource::Unknown));
    assert!(matches!(
        record_field(list_items(&only_unknown)[0], "confidence").value,
        Value::Unit
    ));

    let zero = store.recall("beta", 1000);
    assert_conf_eq(zero.confidence, Some(0.0));
    assert!(matches!(
        zero.source,
        ConfidenceSource::KnowledgeRecall(c) if c == 0.0
    ));
    assert!(format!("{}", zero.value).contains("beta zero fact"));

    // 6 + 2 + 4 = 12 tokens fit the two known entries; the unknown one needs
    // 8 more, so it is skipped and must not taint the result.
    let known_only = store.recall("alpha", 12);
    let text = format!("{}", known_only.value);
    assert!(text.contains("alpha alpha known fact"), "got: {text}");
    assert!(text.contains("alpha other fact"), "got: {text}");
    assert!(!text.contains("unknown"), "got: {text}");
    assert_conf_eq(known_only.confidence, Some(0.6));

    let tainted = store.recall("alpha", 1000);
    let text = format!("{}", tainted.value);
    assert!(text.contains("alpha gamma unknown fact"), "got: {text}");
    assert!(tainted.confidence.is_none());
    assert!(matches!(tainted.source, ConfidenceSource::Unknown));

    let opened = store.open(&known1_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.9));
    assert!(matches!(
        opened.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 0.9).abs() < 1e-6
    ));
    let opened = store.open(&unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));
    let opened = store.open(&zero_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.0));

    let reloaded = open_store(&path);
    let entries = reloaded.export_entries();
    assert_conf_eq(
        find_entry(&entries, "alpha alpha known fact").confidence,
        Some(0.9),
    );
    assert_conf_eq(
        find_entry(&entries, "alpha other fact").confidence,
        Some(0.6),
    );
    assert_conf_eq(find_entry(&entries, "beta zero fact").confidence, Some(0.0));
    assert!(find_entry(&entries, "alpha gamma unknown fact")
        .confidence
        .is_none());
}

#[test]
fn recall_counts_only_entries_it_returns() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    let huge = format!("{}huge unknown fact", "token ".repeat(50));
    store
        .learn_direct_with_confidence(&huge, None, None)
        .unwrap();
    store
        .learn_direct_with_confidence("token small known fact", None, Some(0.9))
        .unwrap();

    let best = store.recall("token", 20);
    let text = format!("{}", best.value);
    assert!(text.contains("token small known fact"), "got: {text}");
    assert!(!text.contains("huge unknown fact"), "got: {text}");
    assert_conf_eq(best.confidence, Some(0.9));
    assert!(matches!(
        best.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 0.9).abs() < 1e-6
    ));

    let both = store.recall("token", 1000);
    let text = format!("{}", both.value);
    assert!(text.contains("huge unknown fact"), "got: {text}");
    assert!(text.contains("token small known fact"), "got: {text}");
    assert!(both.confidence.is_none());
    assert!(matches!(both.source, ConfidenceSource::Unknown));
}

#[test]
fn readback_is_lower_of_match_and_stored_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    store
        .learn_direct_with_confidence("matchterm alpha fact", None, Some(0.95))
        .unwrap();
    let id = entry_id(&store, "matchterm alpha fact");

    // One of two query terms matches, plus the single-hit bonus: match 0.6.
    let recalled = store.recall("matchterm unrelated", 1000);
    assert!(format!("{}", recalled.value).contains("matchterm alpha fact"));
    assert_conf_eq(recalled.confidence, Some(0.6));
    let listed = store.list("matchterm unrelated", 5);
    assert_conf_eq(listed.confidence, Some(0.6));
    let records = list_items(&listed);
    assert_eq!(records.len(), 1);
    assert_conf_eq(records[0].confidence, Some(0.6));
    assert_num_json(record_field(records[0], "confidence"), 0.95);

    let opened = store.open(&id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.95));
}

#[test]
fn export_above_confidence_excludes_unknown_entries() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    store
        .learn_direct_with_confidence("unknown export fact", None, None)
        .unwrap();
    store
        .learn_direct_with_confidence("zero export fact", None, Some(0.0))
        .unwrap();
    store
        .learn_direct_with_confidence("half export fact", None, Some(0.5))
        .unwrap();
    store
        .learn_direct_with_confidence("full export fact", None, Some(1.0))
        .unwrap();

    let all = store.export_above_confidence(0.0);
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|entry| entry.confidence.is_some()));
    assert!(all.iter().any(|entry| entry.confidence == Some(0.0)));
    assert!(all
        .iter()
        .all(|entry| !entry.content.contains("unknown export")));

    let above = store.export_above_confidence(0.4);
    assert_eq!(above.len(), 2);
    assert!(above
        .iter()
        .any(|entry| entry.content.contains("half export")));
    assert!(above
        .iter()
        .any(|entry| entry.content.contains("full export")));

    let only_full = store.export_above_confidence(0.9);
    assert_eq!(only_full.len(), 1);
    assert!(only_full[0].content.contains("full export"));

    let exported = store.export_entries();
    assert_eq!(exported.len(), 4);
    assert!(exported
        .iter()
        .any(|entry| entry.content.contains("unknown export") && entry.confidence.is_none()));
}

#[test]
fn old_store_with_numeric_confidences_loads_unchanged() {
    let tmp = TempDir::new().unwrap();
    let (dir, path) = store_path(&tmp, "legacy");
    std::fs::create_dir_all(&dir).unwrap();
    let legacy = serde_json::json!([
        {
            "id": "old-direct",
            "content": "legacy oldmarker direct fact",
            "source": "Direct",
            "confidence": 0.8,
            "created_at": "2024-01-01T00:00:00Z",
            "last_accessed": "2024-01-01T00:00:00Z",
            "access_count": 1,
            "success_associations": 0
        },
        {
            "id": "old-interaction",
            "content": "Q: oldmarker question\nA: oldmarker answer",
            "source": {
                "Interaction": {
                    "question": "oldmarker question",
                    "answer": "oldmarker answer",
                    "confidence": 0.4
                }
            },
            "confidence": 0.4,
            "created_at": "2024-01-01T00:00:00Z",
            "last_accessed": "2024-01-01T00:00:00Z",
            "access_count": 0,
            "success_associations": 0
        }
    ]);
    std::fs::write(
        dir.join("knowledge.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    )
    .unwrap();

    let mut store = KnowledgeStore::new(&path, Some(100), None).unwrap();
    assert_eq!(store.entry_count(), 2);
    let entries = store.export_entries();
    assert_conf_eq(
        find_entry(&entries, "oldmarker direct fact").confidence,
        Some(0.8),
    );
    let interaction = find_entry(&entries, "oldmarker answer");
    assert_conf_eq(interaction.confidence, Some(0.4));
    match &interaction.source {
        KnowledgeSource::Interaction {
            question,
            answer,
            confidence,
        } => {
            assert_eq!(question, "oldmarker question");
            assert_eq!(answer, "oldmarker answer");
            assert_conf_eq(*confidence, Some(0.4));
        }
        other => panic!("expected Interaction source, got {other:?}"),
    }

    let opened = store.open("old-direct", 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.8));
    assert!(matches!(
        opened.source,
        ConfidenceSource::KnowledgeRecall(c) if (c - 0.8).abs() < 1e-6
    ));
    let opened = store.open("old-interaction", 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.4));

    let recalled = store.recall("oldmarker", 1000);
    let text = format!("{}", recalled.value);
    assert!(text.contains("legacy oldmarker direct fact"), "got: {text}");
    assert!(text.contains("oldmarker answer"), "got: {text}");
    assert_conf_eq(recalled.confidence, Some(0.4));
}

#[test]
fn unknown_confidence_serializes_as_null_and_old_reader_rejects_it() {
    let tmp = TempDir::new().unwrap();
    let (dir, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    store
        .learn_direct_with_confidence("knownmarker fact", None, Some(0.8))
        .unwrap();
    store
        .learn_direct_with_confidence("unknownmarker fact", None, None)
        .unwrap();

    let raw = std::fs::read_to_string(dir.join("knowledge.json")).unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
    assert_eq!(entries.len(), 2);
    let known_json = entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content.contains("knownmarker"))
        })
        .unwrap();
    let unknown_json = entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content.contains("unknownmarker"))
        })
        .unwrap();
    assert!((known_json["confidence"].as_f64().unwrap() - 0.8).abs() < 1e-6);
    assert!(unknown_json["confidence"].is_null());

    let reloaded = open_store(&path);
    let entries = reloaded.export_entries();
    assert_conf_eq(find_entry(&entries, "knownmarker").confidence, Some(0.8));
    assert!(find_entry(&entries, "unknownmarker").confidence.is_none());

    #[derive(serde::Deserialize)]
    struct OldEntry {
        confidence: f32,
    }
    assert!(
        serde_json::from_value::<OldEntry>(unknown_json.clone()).is_err(),
        "an older f32 reader must reject a null confidence, not read it as certain"
    );
    let old_known: OldEntry =
        serde_json::from_value(known_json.clone()).expect("old shape reads numeric confidence");
    assert!((old_known.confidence - 0.8).abs() < 1e-6);
}

#[test]
fn package_round_trip_preserves_unknown_confidence_and_uses_zero_for_average() {
    let entries = vec![
        knowledge_entry("pkg known one", Some(1.0)),
        knowledge_entry("pkg known two", Some(0.8)),
        knowledge_entry("pkg unknown", None),
        knowledge_entry("pkg zero", Some(0.0)),
    ];
    let schema = AgentSchema {
        fields: vec![],
        knowledge_config: None,
    };
    let pkg = build_package("agent", "agent-1", None, schema, entries);
    assert_eq!(pkg.format_version, "1.0");
    assert!((pkg.metadata.expertise.avg_confidence - 0.45).abs() < 1e-6);
    let inspection = inspect_package(&pkg);
    assert!(
        inspection.contains("4 entries, avg confidence 0.45"),
        "inspection: {inspection}"
    );

    let json = serde_json::to_string_pretty(&pkg).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
    let pkgs = doc["knowledge"].as_array().unwrap();
    assert_eq!(pkgs.len(), 4);
    let unknown_json = pkgs
        .iter()
        .find(|entry| entry["content"] == "pkg unknown")
        .unwrap();
    assert!(unknown_json["confidence"].is_null());
    let known_json = pkgs
        .iter()
        .find(|entry| entry["content"] == "pkg known one")
        .unwrap();
    assert!((known_json["confidence"].as_f64().unwrap() - 1.0).abs() < 1e-6);

    let loaded = load_package(&json).unwrap();
    assert_eq!(loaded.format_version, "1.0");
    verify_integrity(&loaded).unwrap();
    assert_conf_eq(
        find_entry(&loaded.knowledge, "pkg known one").confidence,
        Some(1.0),
    );
    assert_conf_eq(
        find_entry(&loaded.knowledge, "pkg known two").confidence,
        Some(0.8),
    );
    assert!(find_entry(&loaded.knowledge, "pkg unknown")
        .confidence
        .is_none());
    assert_conf_eq(
        find_entry(&loaded.knowledge, "pkg zero").confidence,
        Some(0.0),
    );

    let prepared = prepare_imported_entries(&loaded, 0.7);
    assert_eq!(prepared.len(), 4);
    let unknown = find_entry(&prepared, "pkg unknown");
    assert!(unknown.confidence.is_none());
    assert!(matches!(
        &unknown.source,
        KnowledgeSource::AgentTransfer { .. }
    ));
    assert_conf_eq(find_entry(&prepared, "pkg known one").confidence, Some(0.7));
    assert_conf_eq(find_entry(&prepared, "pkg known two").confidence, Some(0.7));
    assert_conf_eq(find_entry(&prepared, "pkg zero").confidence, Some(0.0));

    #[derive(serde::Deserialize)]
    struct OldKnowledgeEntry {
        confidence: f32,
    }
    #[derive(serde::Deserialize)]
    struct OldPackage {
        format_version: String,
        knowledge: Vec<OldKnowledgeEntry>,
    }
    assert!(
        serde_json::from_str::<OldPackage>(&json).is_err(),
        "an old package reader must reject the package containing unknown confidence"
    );
    let known_pkg = build_package(
        "agent",
        "agent-1",
        None,
        AgentSchema {
            fields: vec![],
            knowledge_config: None,
        },
        vec![knowledge_entry("pkg known one", Some(1.0))],
    );
    let known_json = serde_json::to_string(&known_pkg).unwrap();
    let old_parsed: OldPackage =
        serde_json::from_str(&known_json).expect("old package reader reads known-only package");
    assert_eq!(old_parsed.format_version, "1.0");
    assert_eq!(old_parsed.knowledge.len(), 1);
    assert!((old_parsed.knowledge[0].confidence - 1.0).abs() < 1e-6);
}

#[test]
fn cli_export_import_inspect_preserve_unknown_confidence() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let store_dir = dir.join("store");
    let store = store_dir.to_string_lossy().replace('\\', "/");
    let mut store_file = KnowledgeStore::new(&store, Some(100), None).unwrap();
    store_file
        .learn_direct_with_confidence("cli known fact", None, Some(1.0))
        .unwrap();
    store_file
        .learn_direct_with_confidence("cli unknown fact", None, None)
        .unwrap();
    drop(store_file);

    let program = dir.join("keeper.forge");
    std::fs::write(
        &program,
        format!("agent keeper\n  knowledge store: \"{store}\"\n  on ping\n    give \"pong\"\n"),
    )
    .unwrap();
    let package = dir.join("keeper.forgepkg.json");

    let exported = run_forge(
        dir,
        &[
            "export",
            "--json",
            program.to_str().unwrap(),
            "--output",
            package.to_str().unwrap(),
        ],
    );
    assert_eq!(
        exported.status.code(),
        Some(0),
        "export failed: stderr={}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let export_doc = parse_json(&exported);
    assert_eq!(export_doc["status"], "success");
    assert_eq!(export_doc["data"]["entries"], 2);

    let package_text = std::fs::read_to_string(&package).unwrap();
    let package_json: serde_json::Value = serde_json::from_str(&package_text).unwrap();
    assert_eq!(package_json["format_version"], "1.0");
    let package_entries = package_json["knowledge"].as_array().unwrap();
    assert_eq!(package_entries.len(), 2);
    let package_unknown = package_entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content.contains("cli unknown"))
        })
        .unwrap();
    assert!(package_unknown["confidence"].is_null());
    let package_known = package_entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_str()
                .is_some_and(|content| content.contains("cli known"))
        })
        .unwrap();
    assert!((package_known["confidence"].as_f64().unwrap() - 1.0).abs() < 1e-6);

    let inspected = run_forge(dir, &["inspect", "--json", package.to_str().unwrap()]);
    assert_eq!(
        inspected.status.code(),
        Some(0),
        "inspect failed: stderr={}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let inspect_doc = parse_json(&inspected);
    assert_eq!(inspect_doc["status"], "success");
    let rendered = inspect_doc["data"]["inspection"].as_str().unwrap();
    assert!(
        rendered.contains("2 entries, avg confidence 0.50"),
        "inspection: {rendered}"
    );

    let target = dir.join("target");
    let target_arg = target.to_string_lossy().replace('\\', "/");
    let imported = run_forge(
        dir,
        &[
            "import",
            "--json",
            package.to_str().unwrap(),
            "--into",
            &target_arg,
            "--confidence-cap",
            "0.4",
        ],
    );
    assert_eq!(
        imported.status.code(),
        Some(0),
        "import failed: stdout={} stderr={}",
        String::from_utf8_lossy(&imported.stdout),
        String::from_utf8_lossy(&imported.stderr)
    );
    let import_doc = parse_json(&imported);
    assert_eq!(import_doc["status"], "success");
    assert_eq!(import_doc["data"]["imported"], 2);
    assert!((import_doc["data"]["confidence_cap"].as_f64().unwrap() - 0.4).abs() < 1e-6);

    let mut target_store = KnowledgeStore::new(&target_arg, None, None).unwrap();
    let entries = target_store.export_entries();
    assert_eq!(entries.len(), 2);
    assert_conf_eq(find_entry(&entries, "cli known").confidence, Some(0.4));
    assert!(find_entry(&entries, "cli unknown").confidence.is_none());
    let unknown_id = entry_id(&target_store, "cli unknown");
    let opened = target_store.open(&unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));
    let known_id = entry_id(&target_store, "cli known");
    let opened = target_store.open(&known_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.4));
}

#[tokio::test]
async fn program_supersede_keeps_content_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let mut seed = open_store(&store);
    seed.learn_direct_with_confidence("oldmarker known fact", Some("TASKS"), Some(1.0))
        .unwrap();
    seed.learn_direct_with_confidence("oldmarker unknown fact", Some("OTHER"), Some(1.0))
        .unwrap();
    seed.learn_direct_with_confidence("oldmarker literal fact", Some("LITERAL"), Some(1.0))
        .unwrap();
    let known_id = entry_id(&seed, "oldmarker known fact");
    let unknown_id = entry_id(&seed, "oldmarker unknown fact");
    let literal_id = entry_id(&seed, "oldmarker literal fact");
    drop(seed);

    let source = format!(
        r#"agent keeper
  knowledge store: "{store}"
  on replace(old_id: Text, content: Text)
    give knowledge.supersede(id: old_id, content: content)
  on replace_literal(old_id: Text)
    give knowledge.supersede(id: old_id, content: "newmarker literal replacement")
"#
    );

    let result = dispatch_event(
        &source,
        "replace",
        text_params(&[
            ("old_id", &known_id, Some(1.0)),
            ("content", "newmarker known replacement", Some(0.65)),
        ]),
    )
    .await;
    assert_conf_eq(result.confidence, Some(1.0));
    assert!(matches!(result.source, ConfidenceSource::Deterministic));
    let new_known_id = match &result.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got {other:?}"),
    };

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 3);
    let replaced = find_entry(&entries, "newmarker known replacement");
    assert_eq!(replaced.id, new_known_id);
    assert_eq!(replaced.category.as_deref(), Some("TASKS"));
    assert!(matches!(replaced.source, KnowledgeSource::Direct));
    assert_conf_eq(replaced.confidence, Some(0.65));
    let err = reloaded.open(&known_id, 100).unwrap_err();
    assert!(
        matches!(&err, RuntimeError::FlowError(message) if message.contains(&new_known_id)),
        "unexpected error: {err:?}"
    );
    let opened = reloaded.open(&new_known_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(0.65));

    let result = dispatch_event(
        &source,
        "replace",
        text_params(&[
            ("old_id", &unknown_id, Some(1.0)),
            ("content", "newmarker unknown replacement", None),
        ]),
    )
    .await;
    assert_conf_eq(result.confidence, Some(1.0));
    let new_unknown_id = match &result.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got {other:?}"),
    };

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 3);
    let replaced = find_entry(&entries, "newmarker unknown replacement");
    assert_eq!(replaced.id, new_unknown_id);
    assert_eq!(replaced.category.as_deref(), Some("OTHER"));
    assert!(replaced.confidence.is_none());
    let opened = reloaded.open(&new_unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));

    let result = dispatch_event(
        &source,
        "replace_literal",
        text_params(&[("old_id", &literal_id, Some(1.0))]),
    )
    .await;
    assert_conf_eq(result.confidence, Some(1.0));
    let new_literal_id = match &result.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got {other:?}"),
    };

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    let replaced = find_entry(&entries, "newmarker literal replacement");
    assert_eq!(replaced.id, new_literal_id);
    assert_eq!(replaced.category.as_deref(), Some("LITERAL"));
    assert_conf_eq(replaced.confidence, Some(1.0));
    let opened = reloaded.open(&new_literal_id, 100).unwrap();
    assert_conf_eq(opened.confidence, Some(1.0));
}

#[tokio::test]
async fn endpoint_supersede_keeps_content_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let mut seed = open_store(&store);
    seed.learn_direct_with_confidence("OLD endpoint fact", None, Some(1.0))
        .unwrap();
    let old_id = entry_id(&seed, "OLD endpoint fact");

    let source = "\
endpoint save(existing: Text, replacement: Text) -> Text
  give knowledge.supersede(id: existing, content: replacement)
";
    let program = forge::parser::parse(source).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_knowledge_store(seed);

    let result = executor
        .exec_endpoint(
            "save",
            text_params(&[
                ("existing", &old_id, Some(1.0)),
                ("replacement", "NEW endpoint known fact", Some(0.7)),
            ]),
            None,
        )
        .await
        .expect("known endpoint supersede");
    assert_conf_eq(result.value.confidence, Some(1.0));
    assert!(matches!(
        result.value.source,
        ConfidenceSource::Deterministic
    ));
    let new_known_id = match &result.value.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got {other:?}"),
    };

    let reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, new_known_id);
    assert_conf_eq(entries[0].confidence, Some(0.7));
    drop(reloaded);

    let result = executor
        .exec_endpoint(
            "save",
            text_params(&[
                ("existing", &new_known_id, Some(1.0)),
                ("replacement", "NEW endpoint unknown fact", None),
            ]),
            None,
        )
        .await
        .expect("unknown endpoint supersede");
    assert_conf_eq(result.value.confidence, Some(1.0));
    let new_unknown_id = match &result.value.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got {other:?}"),
    };

    let mut reloaded = open_store(&store);
    let entries = reloaded.export_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, new_unknown_id);
    assert!(entries[0].confidence.is_none());
    let opened = reloaded.open(&new_unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none());
    assert!(matches!(opened.source, ConfidenceSource::Unknown));
}

#[tokio::test]
async fn knowledge_query_list_and_open_use_stored_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let mut seed = open_store(&store);
    seed.learn_direct_with_confidence("knownprog marker alpha fact", None, Some(0.6))
        .unwrap();
    seed.learn_direct_with_confidence("unknownprog marker alpha fact", None, None)
        .unwrap();
    drop(seed);

    let source = format!(
        r#"agent reader
  knowledge store: "{store}"
  on query_known
    q = knowledge.query(query: "knownprog", max_tokens: 1000)
    when q.sure -> give "QUERY_SURE:{{q}}"
    when q.unsure -> give "QUERY_UNSURE:{{q}}"
    else -> give "QUERY_ELSE:{{q}}"
  on query_unknown
    q = knowledge.query(query: "unknownprog", max_tokens: 1000)
    when q.sure -> give "QUERY_SURE:{{q}}"
    when q.unsure -> give "QUERY_UNSURE:{{q}}"
    else -> give "QUERY_ELSE:{{q}}"
  on list_unknown
    refs = knowledge.list(query: "unknownprog", limit: 5)
    when refs.sure -> give "LIST_SURE"
    else -> give "LIST_ELSE:{{refs}}"
  on list_field_unknown
    refs = knowledge.list(query: "unknownprog", limit: 1)
    first = refs[0]
    c = first.confidence
    when c.sure -> give "FIELD_SURE:{{c}}"
    else -> give "FIELD_ELSE:{{c}}"
  on open_known
    refs = knowledge.list(query: "knownprog", limit: 1)
    opened = knowledge.open(id: refs[0].id, max_tokens: 1000)
    when opened.sure -> give "OPEN_SURE:{{opened}}"
    when opened.unsure -> give "OPEN_UNSURE:{{opened}}"
    else -> give "OPEN_ELSE:{{opened}}"
  on open_unknown
    refs = knowledge.list(query: "unknownprog", limit: 1)
    opened = knowledge.open(id: refs[0].id, max_tokens: 1000)
    when opened.sure -> give "OPEN_SURE:{{opened}}"
    when opened.unsure -> give "OPEN_UNSURE:{{opened}}"
    else -> give "OPEN_ELSE:{{opened}}"
"#
    );

    let result = dispatch_event(&source, "query_known", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("QUERY_UNSURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.6));

    let result = dispatch_event(&source, "query_unknown", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("QUERY_ELSE:")),
        "got: {:?}",
        result.value
    );
    assert!(result.confidence.is_none());

    let result = dispatch_event(&source, "list_unknown", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("LIST_ELSE:")),
        "got: {:?}",
        result.value
    );
    assert!(result.confidence.is_none());

    let result = dispatch_event(&source, "list_field_unknown", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text == "FIELD_ELSE:()"),
        "got: {:?}",
        result.value
    );
    assert!(result.confidence.is_none());

    let result = dispatch_event(&source, "open_known", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("OPEN_UNSURE:")),
        "got: {:?}",
        result.value
    );
    assert_conf_eq(result.confidence, Some(0.6));

    let result = dispatch_event(&source, "open_unknown", HashMap::new()).await;
    assert!(
        matches!(&result.value, Value::Text(text) if text.starts_with("OPEN_ELSE:")),
        "got: {:?}",
        result.value
    );
    assert!(result.confidence.is_none());
}

#[tokio::test]
async fn spawn_with_knowledge_cap_preserves_unknown_and_zero() {
    let tmp = TempDir::new().unwrap();
    let (_, parent_store) = store_path(&tmp, "parent");
    let (_, child_store) = store_path(&tmp, "child");
    let mut parent = open_store(&parent_store);
    parent
        .learn_direct_with_confidence("TASKS high marker fact", Some("TASKS"), Some(1.0))
        .unwrap();
    parent
        .learn_direct_with_confidence("TASKS low marker fact", Some("TASKS"), Some(0.5))
        .unwrap();
    parent
        .learn_direct_with_confidence("TASKS zero marker fact", Some("TASKS"), Some(0.0))
        .unwrap();
    parent
        .learn_direct_with_confidence("TASKS unknown marker fact", Some("TASKS"), None)
        .unwrap();
    drop(parent);

    let source = format!(
        r#"agent worker
  knowledge store: "{child_store}"
  on start
    say "worker up"

  if stuck for 3 turns
    escalate to human

agent parent
  knowledge store: "{parent_store}"
  on start
    spawn worker as "worker_1"
      with knowledge where category == "TASKS"
      with confidence_cap: 0.8

fn main
  spawn parent as "p"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None);
    executor.run().await.expect("program should run");

    let mut child = KnowledgeStore::new(&child_store, None, None).unwrap();
    let entries = child.export_entries();
    assert_eq!(entries.len(), 4);
    for entry in &entries {
        assert_eq!(entry.category.as_deref(), Some("TASKS"));
        assert!(matches!(
            entry.source,
            KnowledgeSource::AgentTransfer { .. }
        ));
    }
    assert_conf_eq(find_entry(&entries, "high marker").confidence, Some(0.8));
    assert_conf_eq(find_entry(&entries, "low marker").confidence, Some(0.5));
    assert_conf_eq(find_entry(&entries, "zero marker").confidence, Some(0.0));
    assert!(find_entry(&entries, "unknown marker").confidence.is_none());

    let unknown = child.recall("unknown", 1000);
    assert!(format!("{}", unknown.value).contains("unknown marker"));
    assert!(unknown.confidence.is_none());
    assert!(matches!(unknown.source, ConfidenceSource::Unknown));
    let zero = child.recall("zero", 1000);
    assert_conf_eq(zero.confidence, Some(0.0));
    let all = child.recall("TASKS", 1000);
    assert!(format!("{}", all.value).contains("unknown marker"));
    assert_conf_eq(all.confidence, Some(0.0));

    let parent = KnowledgeStore::new(&parent_store, None, None).unwrap();
    let entries = parent.export_entries();
    assert_conf_eq(find_entry(&entries, "high marker").confidence, Some(1.0));
    assert!(find_entry(&entries, "unknown marker").confidence.is_none());
}

#[test]
fn same_text_learned_again_keeps_more_certain_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);

    for (content, first, second) in [
        ("repeat low high fact", Some(0.3), Some(1.0)),
        ("repeat high low fact", Some(1.0), Some(0.3)),
        ("repeat unknown known fact", None, Some(0.6)),
        ("repeat known unknown fact", Some(0.6), None),
    ] {
        store
            .learn_direct_with_confidence(content, None, first)
            .unwrap();
        store
            .learn_direct_with_confidence(content, None, second)
            .unwrap();
    }

    store
        .learn_from_interaction_with_confidence("same question", "same answer", Some(0.3), None)
        .unwrap();
    store
        .learn_from_interaction_with_confidence("same question", "same answer", Some(1.0), None)
        .unwrap();

    store
        .learn_direct_with_confidence("import marker fact", None, Some(0.4))
        .unwrap();
    assert_eq!(
        store
            .merge_imported(vec![knowledge_entry("import marker fact", Some(0.9))])
            .unwrap(),
        0
    );
    store
        .merge_imported(vec![knowledge_entry("import marker fact", Some(0.2))])
        .unwrap();

    store
        .learn_direct_with_confidence("supersede old fact", None, Some(1.0))
        .unwrap();
    store
        .learn_direct_with_confidence("supersede target fact", None, Some(0.4))
        .unwrap();
    let old_id = entry_id(&store, "supersede old fact");
    let target_id = entry_id(&store, "supersede target fact");
    assert_eq!(
        store
            .supersede_with_confidence(&old_id, "supersede target fact", Some(0.9))
            .unwrap(),
        target_id
    );

    store
        .learn_direct_with_confidence("supersede old two fact", None, Some(1.0))
        .unwrap();
    store
        .learn_direct_with_confidence("supersede target two fact", None, Some(0.9))
        .unwrap();
    let old_two = entry_id(&store, "supersede old two fact");
    let target_two = entry_id(&store, "supersede target two fact");
    assert_eq!(
        store
            .supersede_with_confidence(&old_two, "supersede target two fact", Some(0.2))
            .unwrap(),
        target_two
    );

    let reloaded = open_store(&path);
    for store in [&store, &reloaded] {
        let entries = store.export_entries();
        for (marker, expected) in [
            ("repeat low high", Some(1.0)),
            ("repeat high low", Some(1.0)),
            ("repeat unknown known", Some(0.6)),
            ("repeat known unknown", Some(0.6)),
            ("import marker", Some(0.9)),
            ("supersede target fact", Some(0.9)),
            ("supersede target two", Some(0.9)),
        ] {
            assert_conf_eq(find_entry(&entries, marker).confidence, expected);
        }
        let interaction = find_entry(&entries, "same answer");
        assert_conf_eq(interaction.confidence, Some(1.0));
        match &interaction.source {
            KnowledgeSource::Interaction { confidence, .. } => {
                assert_conf_eq(*confidence, Some(1.0))
            }
            other => panic!("expected Interaction source, got {other:?}"),
        }
    }
}
