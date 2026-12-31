// Confidence of learned knowledge (#849): `learn` stores the confidence of
// the value it stores and reading an entry back is never more certain than it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use forge::ast::TopLevel;
use forge::cli_output::value_json;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::portability::{build_package, load_package, prepare_imported_entries, AgentSchema};
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::knowledge_store::{KnowledgeEntry, KnowledgeSource, KnowledgeStore};
use forge::types::ConfidenceSource;
use tempfile::TempDir;

type Params = HashMap<String, ConfidentValue>;
type EventResult = Result<Option<ConfidentValue>, RuntimeError>;

#[derive(serde::Deserialize)]
struct OldEntry {
    confidence: f32,
}
#[derive(serde::Deserialize)]
struct OldPackage {
    format_version: String,
    knowledge: Vec<OldEntry>,
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    let provider = MockProvider::new("mock").with_default("ok");
    registry.register("mock", Arc::new(provider));
    Arc::new(registry)
}

async fn dispatch_event_result(src: &str, ev: &str, params: Params) -> EventResult {
    let program = forge::parser::parse(src).expect("parse should succeed");
    let mut decl = None;
    for item in &program.items {
        if let TopLevel::Agent(agent) = &item.node {
            decl = Some(agent.as_ref().clone());
        }
    }
    let d = decl.expect("agent in program");
    let a = AgentProcess::new(d, None, mock_registry(), None, program, None, None, None);
    a.dispatch(ev, params).await
}

async fn dispatch_event(src: &str, ev: &str, params: Params) -> ConfidentValue {
    let result = dispatch_event_result(src, ev, params)
        .await
        .expect("dispatch");
    result.expect("value")
}

// Handlers end with `give report(<uncertain value>)`; the task prints the
// confidence level and keeps the value's confidence.
const REPORT_TASK: &str = "task report\n  needs prior: Text\n  gives Text\n  do\n    when prior.sure -> give \"SURE:{prior}\"\n    when prior.unsure -> give \"UNSURE:{prior}\"\n    else -> give \"ELSE:{prior}\"\n";
fn agent_source(store: &str, handlers: &str) -> String {
    format!("agent learner\n  knowledge store: \"{store}\"\n{handlers}\n{REPORT_TASK}")
}

fn text_params(pairs: &[(&str, &str, Option<f32>)]) -> Params {
    let mut params = HashMap::new();
    for (name, text, confidence) in pairs {
        let value = Value::Text(text.to_string());
        let value = match confidence {
            Some(c) => ConfidentValue::from_llm(value, *c),
            None => ConfidentValue::unknown(value),
        };
        params.insert(name.to_string(), value);
    }
    params
}

fn store_path(tmp: &TempDir, name: &str) -> (PathBuf, String) {
    let dir = tmp.path().join(name);
    let path = dir.to_string_lossy().replace('\\', "/");
    (dir, path)
}

fn open_store(path: &str) -> KnowledgeStore {
    KnowledgeStore::new(path, Some(100), None).unwrap()
}

fn learn(store: &mut KnowledgeStore, content: &str, confidence: Option<f32>) {
    store
        .learn_direct_with_confidence(content, None, confidence)
        .unwrap();
}

fn find_entry<'a>(entries: &'a [KnowledgeEntry], marker: &str) -> &'a KnowledgeEntry {
    entries
        .iter()
        .find(|e| e.content.contains(marker))
        .expect("entry")
}

fn stored_conf(entries: &[KnowledgeEntry], marker: &str) -> Option<f32> {
    find_entry(entries, marker).confidence
}

fn entry_id(store: &KnowledgeStore, marker: &str) -> String {
    find_entry(&store.export_entries(), marker).id.clone()
}

fn list_items(value: &ConfidentValue) -> &[ConfidentValue] {
    let Value::List(items) = &value.value else {
        panic!("not a list")
    };
    items
}

fn confidence_field(record: &ConfidentValue) -> &ConfidentValue {
    let Value::Record(fields) = &record.value else {
        panic!("not a record")
    };
    fields.get("confidence").expect("confidence field")
}

fn assert_conf_eq(actual: Option<f32>, expected: Option<f32>) {
    let key = |c: Option<f32>| c.map(|v| (v * 1e6).round() as i64);
    assert_eq!(key(actual), key(expected), "actual {actual:?}");
}

fn assert_starts(result: &ConfidentValue, prefix: &str, expected: Option<f32>) {
    let text = format!("{}", result.value);
    assert!(text.starts_with(prefix), "{text}");
    assert_conf_eq(result.confidence, expected);
}

fn source_conf(entry: &KnowledgeEntry) -> Option<f32> {
    match &entry.source {
        KnowledgeSource::Interaction { confidence, .. } => *confidence,
        other => panic!("expected Interaction source, got {other:?}"),
    }
}

fn json_entry<'a>(entries: &'a [serde_json::Value], marker: &str) -> &'a serde_json::Value {
    entries
        .iter()
        .find(|e| e["content"].as_str().is_some_and(|c| c.contains(marker)))
        .expect("json")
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
    cmd.args(args).current_dir(dir);
    cmd.env("HOME", dir).env("FORGE_MOCK", "1");
    cmd.env_remove("FORGE_CONFIG");
    cmd.env_remove("FORGE_APP_CONFIG");
    cmd.env_remove("FORGE_OUTPUT");
    cmd.env_remove("FORGE_PROVIDER");
    cmd.env_remove("FORGE_TRACE");
    cmd.env_remove("FORGE_STORAGE_ROOT");
    cmd.env_remove("FORGE_BUDGET");
    cmd.output().expect("run forge binary")
}

fn forge_json(dir: &Path, args: &[&str]) -> serde_json::Value {
    let output = run_forge(dir, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr={stderr}");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stdout json");
    assert_eq!(doc["status"], "success");
    doc["data"].clone()
}

#[tokio::test]
async fn answer_that_is_not_sure_is_learned_and_read_back_not_sure() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let handlers =
        "  on remember(answer: Text)\n    learn answer\n    give report(recall \"marker\")\n";
    let source = agent_source(&store, handlers);
    let params = text_params(&[("answer", "marker fact", Some(0.7))]);
    let result = dispatch_event(&source, "remember", params).await;
    assert_starts(&result, "UNSURE:", Some(0.7));
}

#[tokio::test]
async fn direct_learn_keeps_known_and_unknown_confidence() {
    let tmp = TempDir::new().unwrap();
    let (dir, store) = store_path(&tmp, "store");
    let doc = tmp.path().join("doc.md");
    std::fs::write(&doc, "docmark fact about files").unwrap();
    let doc_path = doc.to_string_lossy().replace('\\', "/");
    let source = agent_source(&store, "  on remember_template(answer: Text)\n    learn \"tplmark template {answer}\"\n    give report(recall \"tplmark\")\n  on literal\n    learn \"litmark literal fact\"\n    give report(recall \"litmark\")\n  on remember(answer: Text)\n    learn answer\n    give report(recall \"unkmark\")\n  on document(path: Text)\n    learn from document(path)\n    give report(recall \"docmark\")\n");
    let params = text_params(&[("answer", "templated", Some(0.6))]);
    let result = dispatch_event(&source, "remember_template", params).await;
    assert_starts(&result, "UNSURE:", Some(0.6));
    dispatch_event(&source, "literal", HashMap::new()).await;
    let params = text_params(&[("answer", "unkmark fact", None)]);
    let result = dispatch_event(&source, "remember", params).await;
    assert_starts(&result, "ELSE:", None);
    dispatch_event(
        &source,
        "document",
        text_params(&[("path", &doc_path, Some(0.2))]),
    )
    .await;

    let entries = open_store(&store).export_entries();
    assert_eq!(entries.len(), 4);
    assert_conf_eq(stored_conf(&entries, "tplmark"), Some(0.6));
    assert_conf_eq(stored_conf(&entries, "litmark"), Some(1.0));
    assert_conf_eq(stored_conf(&entries, "unkmark"), None);
    assert_conf_eq(stored_conf(&entries, "docmark"), Some(1.0));
    assert!(matches!(
        find_entry(&entries, "unkmark").source,
        KnowledgeSource::Direct
    ));

    // Unknown confidence is null (old reader rejects it); known stays numeric.
    let raw_text = std::fs::read_to_string(dir.join("knowledge.json")).unwrap();
    let raw: Vec<serde_json::Value> = serde_json::from_str(&raw_text).unwrap();
    let unknown = json_entry(&raw, "unkmark");
    let known = json_entry(&raw, "tplmark");
    assert!(unknown["confidence"].is_null());
    assert!((known["confidence"].as_f64().unwrap() - 0.6).abs() < 1e-6);
    assert!(serde_json::from_value::<OldEntry>(unknown.clone()).is_err());
    let old: OldEntry = serde_json::from_value(known.clone()).expect("old reader reads number");
    assert!((old.confidence - 0.6).abs() < 1e-6);
}

#[tokio::test]
async fn interaction_learning_uses_answer_or_stated_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let source = agent_source(&store, "  on remember(question: Text, answer: Text)\n    learn from interaction(question, answer)\n    give report(recall question)\n  on remember_up(question: Text, answer: Text)\n    learn from interaction(question, answer, 0.9)\n    give report(recall question)\n  on remember_down(question: Text, answer: Text)\n    learn from interaction(question, answer, 0.6)\n    give report(recall question)\n  on remember_bad(question: Text, answer: Text)\n    learn from interaction(question, answer, \"high\")\n    give \"NOERROR\"\n");
    let params = |q: &str, a: &str, c: Option<f32>| {
        text_params(&[("question", q, Some(1.0)), ("answer", a, c)])
    };
    let p = params("q knownarg", "knownarg answer", Some(0.6));
    let r = dispatch_event(&source, "remember", p).await;
    assert_starts(&r, "UNSURE:", Some(0.6));
    let p = params("q unknownarg", "unknownarg answer", None);
    let r = dispatch_event(&source, "remember", p).await;
    assert_starts(&r, "ELSE:", None);
    let p = params("q statedup", "statedup answer", Some(0.2));
    let r = dispatch_event(&source, "remember_up", p).await;
    assert_starts(&r, "SURE:", Some(0.9));
    let p = params("q stateddown", "stateddown answer", Some(0.95));
    let r = dispatch_event(&source, "remember_down", p).await;
    assert_starts(&r, "UNSURE:", Some(0.6));

    let p = params("q badthird", "badthird answer", Some(0.9));
    let err = dispatch_event_result(&source, "remember_bad", p)
        .await
        .unwrap_err();
    assert!(
        matches!(err, RuntimeError::TypeError { expected, got } if expected == "Number" && got == "Text")
    );

    let entries = open_store(&store).export_entries();
    assert_eq!(entries.len(), 4);
    assert!(entries.iter().all(|e| !e.content.contains("badthird")));
    for (marker, expected) in [
        ("knownarg", Some(0.6)),
        ("unknownarg", None),
        ("statedup", Some(0.9)),
        ("stateddown", Some(0.6)),
    ] {
        let entry = find_entry(&entries, marker);
        assert_conf_eq(entry.confidence, expected);
        assert_conf_eq(source_conf(entry), expected);
    }
}

#[test]
fn knowledge_readback_never_exceeds_stored_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    for (content, confidence) in [
        ("alpha alpha known fact", Some(0.9)),
        ("alpha other fact", Some(0.6)),
        ("beta zero fact", Some(0.0)),
        ("alpha gamma unknown fact", None),
    ] {
        learn(&mut store, content, confidence);
    }
    let known1 = entry_id(&store, "alpha alpha known fact");
    let zero_id = entry_id(&store, "beta zero fact");
    let unknown_id = entry_id(&store, "alpha gamma unknown fact");

    let one = store.list("alpha", 1);
    assert_conf_eq(one.confidence, Some(0.9));
    assert_eq!(one.source, ConfidenceSource::KnowledgeRecall(0.9));
    assert_eq!(list_items(&one).len(), 1);
    assert_conf_eq(list_items(&one)[0].confidence, Some(0.9));
    let field = confidence_field(&list_items(&one)[0]);
    assert!(matches!(&field.value, Value::Number(n) if (*n as f32 - 0.9).abs() < 1e-6));

    let two = store.list("alpha", 2);
    assert_conf_eq(two.confidence, Some(0.6));
    assert_eq!(list_items(&two).len(), 2);
    assert!(list_items(&two).iter().all(|r| r.confidence == Some(0.6)));

    let three = store.list("alpha", 3);
    assert_eq!(list_items(&three).len(), 3);
    assert!(three.confidence.is_none() && three.source == ConfidenceSource::Unknown);
    assert!(list_items(&three).iter().all(|r| r.confidence.is_none()));

    let gamma = store.list("gamma", 1);
    let unknown_field = confidence_field(&list_items(&gamma)[0]);
    assert!(matches!(unknown_field.value, Value::Unit));
    assert!(unknown_field.confidence.is_none());
    assert_eq!(unknown_field.source, ConfidenceSource::Unknown);
    assert_eq!(value_json(&unknown_field.value), serde_json::Value::Null);

    let zero = store.recall("beta", 1000);
    assert_conf_eq(zero.confidence, Some(0.0));
    assert_eq!(zero.source, ConfidenceSource::KnowledgeRecall(0.0));
    assert!(format!("{}", zero.value).contains("beta zero fact"));

    // 12 tokens fit the two known entries; the unknown one is skipped.
    let known_only = store.recall("alpha", 12);
    let text = format!("{}", known_only.value);
    assert!(text.contains("alpha alpha known fact") && text.contains("alpha other fact"));
    assert!(!text.contains("unknown"), "got: {text}");
    assert_conf_eq(known_only.confidence, Some(0.6));

    let tainted = store.recall("alpha", 1000);
    assert!(format!("{}", tainted.value).contains("alpha gamma unknown fact"));
    assert!(tainted.confidence.is_none());
    assert_eq!(tainted.source, ConfidenceSource::Unknown);

    assert_conf_eq(store.open(&known1, 100).unwrap().confidence, Some(0.9));
    assert_conf_eq(store.open(&zero_id, 100).unwrap().confidence, Some(0.0));
    let opened = store.open(&unknown_id, 100).unwrap();
    assert!(opened.confidence.is_none() && opened.source == ConfidenceSource::Unknown);

    // Match confidence (0.6) and stored confidence: the lower one wins.
    learn(&mut store, "matchterm delta fact", Some(0.3));
    learn(&mut store, "otherterm zeta fact", Some(0.95));
    let delta_id = entry_id(&store, "matchterm delta fact");
    let zeta_id = entry_id(&store, "otherterm zeta fact");
    let recalled = store.recall("matchterm unrelated", 1000);
    assert!(format!("{}", recalled.value).contains("matchterm delta fact"));
    assert_conf_eq(recalled.confidence, Some(0.3));
    let other = store.recall("otherterm unrelated", 1000);
    assert_conf_eq(other.confidence, Some(0.6));
    let listed = store.list("otherterm unrelated", 5);
    assert_conf_eq(listed.confidence, Some(0.6));
    let record = &list_items(&listed)[0];
    assert_conf_eq(record.confidence, Some(0.6));
    let field = confidence_field(record);
    assert!(matches!(&field.value, Value::Number(n) if (*n as f32 - 0.95).abs() < 1e-6));
    assert_conf_eq(store.open(&delta_id, 100).unwrap().confidence, Some(0.3));
    assert_conf_eq(store.open(&zeta_id, 100).unwrap().confidence, Some(0.95));

    // Exporting above a confidence skips unknown entries.
    let (_, export_path) = store_path(&tmp, "export");
    let mut exports = open_store(&export_path);
    for (content, confidence) in [
        ("unknown export fact", None),
        ("zero export fact", Some(0.0)),
        ("half export fact", Some(0.5)),
        ("full export fact", Some(1.0)),
    ] {
        learn(&mut exports, content, confidence);
    }
    let all = exports.export_above_confidence(0.0);
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|e| e.confidence.is_some()));
    assert_eq!(exports.export_above_confidence(0.4).len(), 2);
    assert_eq!(
        exports.export_above_confidence(0.9)[0].content,
        "full export fact"
    );
    let exported = exports.export_entries();
    assert!(exported
        .iter()
        .any(|e| e.content.contains("unknown") && e.confidence.is_none()));
}

// Guard: existing stores with numeric confidence load unchanged.
#[test]
fn old_store_with_numeric_confidences_loads_unchanged() {
    let tmp = TempDir::new().unwrap();
    let (dir, path) = store_path(&tmp, "legacy");
    let legacy = r#"[
  {"id":"old-direct","content":"legacy oldmarker direct fact","source":"Direct","confidence":0.8,"created_at":"2024-01-01T00:00:00Z","last_accessed":"2024-01-01T00:00:00Z","access_count":1,"success_associations":0},
  {"id":"old-interaction","content":"Q: oldmarker question\nA: oldmarker answer","source":{"Interaction":{"question":"oldmarker question","answer":"oldmarker answer","confidence":0.4}},"confidence":0.4,"created_at":"2024-01-01T00:00:00Z","last_accessed":"2024-01-01T00:00:00Z","access_count":0,"success_associations":0}
]"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("knowledge.json"), legacy).unwrap();

    let mut store = open_store(&path);
    assert_eq!(store.entry_count(), 2);
    let entries = store.export_entries();
    assert_conf_eq(stored_conf(&entries, "oldmarker direct fact"), Some(0.8));
    let interaction = find_entry(&entries, "oldmarker answer");
    assert_conf_eq(interaction.confidence, Some(0.4));
    assert_conf_eq(source_conf(interaction), Some(0.4));
    let recalled = store.recall("oldmarker", 1000);
    assert!(format!("{}", recalled.value).contains("oldmarker"));
    assert_conf_eq(recalled.confidence, Some(0.4));
}

#[test]
fn package_round_trip_preserves_unknown_confidence_and_uses_zero_for_average() {
    let schema = AgentSchema {
        fields: vec![],
        knowledge_config: None,
    };
    let entries = vec![
        knowledge_entry("pkg known one", Some(1.0)),
        knowledge_entry("pkg known two", Some(0.8)),
        knowledge_entry("pkg unknown", None),
        knowledge_entry("pkg zero", Some(0.0)),
    ];
    let build = |entries| build_package("agent", "agent-1", None, schema.clone(), entries);
    let pkg = build(entries);
    assert_eq!(pkg.format_version, "1.0");
    assert!((pkg.metadata.expertise.avg_confidence - 0.45).abs() < 1e-6);

    let json = serde_json::to_string_pretty(&pkg).unwrap();
    let doc = serde_json::to_value(&pkg).unwrap();
    let pkgs = doc["knowledge"].as_array().unwrap();
    assert_eq!(pkgs.len(), 4);
    let unknown = json_entry(pkgs, "pkg unknown");
    let known = json_entry(pkgs, "pkg known one");
    assert!(unknown["confidence"].is_null());
    assert!((known["confidence"].as_f64().unwrap() - 1.0).abs() < 1e-6);

    let loaded = load_package(&json).unwrap();
    assert_eq!(loaded.format_version, "1.0");
    assert_conf_eq(stored_conf(&loaded.knowledge, "known one"), Some(1.0));
    assert_conf_eq(stored_conf(&loaded.knowledge, "known two"), Some(0.8));
    assert_conf_eq(stored_conf(&loaded.knowledge, "unknown"), None);
    assert_conf_eq(stored_conf(&loaded.knowledge, "zero"), Some(0.0));

    let prepared = prepare_imported_entries(&loaded, 0.7);
    let prepared_unknown = find_entry(&prepared, "pkg unknown");
    assert!(prepared_unknown.confidence.is_none());
    assert!(matches!(
        &prepared_unknown.source,
        KnowledgeSource::AgentTransfer { .. }
    ));
    assert_conf_eq(stored_conf(&prepared, "known one"), Some(0.7));
    assert_conf_eq(stored_conf(&prepared, "known two"), Some(0.7));
    assert_conf_eq(stored_conf(&prepared, "zero"), Some(0.0));
    assert_conf_eq(stored_conf(&prepared, "unknown"), None);

    assert!(serde_json::from_str::<OldPackage>(&json).is_err());
    let known_pkg = build(vec![knowledge_entry("pkg known one", Some(1.0))]);
    let known_json = serde_json::to_string(&known_pkg).unwrap();
    let old: OldPackage = serde_json::from_str(&known_json).expect("old package reader");
    assert_eq!(old.format_version, "1.0");
    assert_eq!(old.knowledge.len(), 1);
    assert!((old.knowledge[0].confidence - 1.0).abs() < 1e-6);
}

#[test]
fn cli_export_import_inspect_preserve_unknown_confidence() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let store_arg = dir.join("store").to_string_lossy().replace('\\', "/");
    let mut file = KnowledgeStore::new(&store_arg, Some(100), None).unwrap();
    learn(&mut file, "cli known fact", Some(1.0));
    learn(&mut file, "cli unknown fact", None);
    drop(file);

    let program = dir.join("keeper.forge");
    let text =
        format!("agent keeper\n  knowledge store: \"{store_arg}\"\n  on ping\n    give \"pong\"\n");
    std::fs::write(&program, text).unwrap();
    let package = dir.join("keeper.forgepkg.json");
    let prog = program.to_str().unwrap();
    let pkg = package.to_str().unwrap();
    let exported = forge_json(dir, &["export", "--json", prog, "--output", pkg]);
    assert_eq!(exported["entries"], 2);

    let package_text = std::fs::read_to_string(&package).unwrap();
    let package_json: serde_json::Value = serde_json::from_str(&package_text).unwrap();
    assert_eq!(package_json["format_version"], "1.0");
    let package_entries = package_json["knowledge"].as_array().unwrap();
    assert!(json_entry(package_entries, "cli unknown")["confidence"].is_null());
    let known_conf = json_entry(package_entries, "cli known")["confidence"]
        .as_f64()
        .unwrap();
    assert!((known_conf - 1.0).abs() < 1e-6);

    let inspected = forge_json(dir, &["inspect", "--json", pkg]);
    let rendered = inspected["inspection"].as_str().unwrap();
    assert!(rendered.contains("2 entries, avg confidence 0.50"));

    let tgt = dir.join("target").to_string_lossy().replace('\\', "/");
    let import_args = [
        "import",
        "--json",
        pkg,
        "--into",
        &tgt,
        "--confidence-cap",
        "0.4",
    ];
    let imported = forge_json(dir, &import_args);
    assert_eq!(imported["imported"], 2);
    assert!((imported["confidence_cap"].as_f64().unwrap() - 0.4).abs() < 1e-6);
    let target = KnowledgeStore::new(&tgt, None, None).unwrap();
    let entries = target.export_entries();
    assert_conf_eq(stored_conf(&entries, "cli known"), Some(0.4));
    assert_conf_eq(stored_conf(&entries, "cli unknown"), None);
}

#[tokio::test]
async fn program_supersede_keeps_content_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let mut seed = open_store(&store);
    let old = [
        "oldmarker known fact",
        "oldmarker unknown fact",
        "oldmarker literal fact",
    ];
    let cats = ["TASKS", "OTHER", "LITERAL"];
    for (content, category) in old.iter().zip(cats) {
        seed.learn_direct_with_confidence(content, Some(category), Some(1.0))
            .unwrap();
    }
    let ids = [
        entry_id(&seed, old[0]),
        entry_id(&seed, old[1]),
        entry_id(&seed, old[2]),
    ];
    drop(seed);

    let source = agent_source(&store, "  on replace(old_id: Text, content: Text)\n    give knowledge.supersede(id: old_id, content: content)\n  on replace_literal(old_id: Text)\n    give knowledge.supersede(id: old_id, content: \"newmarker literal replacement\")\n");
    let new = [
        "newmarker known replacement",
        "newmarker unknown replacement",
        "newmarker literal replacement",
    ];
    let new_conf = [Some(0.65), None, None];
    let expected = [Some(0.65), None, Some(1.0)];
    for i in 0..3 {
        let result = if i == 2 {
            let p = text_params(&[("old_id", &ids[i], Some(1.0))]);
            dispatch_event(&source, "replace_literal", p).await
        } else {
            let p = text_params(&[
                ("old_id", &ids[i], Some(1.0)),
                ("content", new[i], new_conf[i]),
            ]);
            dispatch_event(&source, "replace", p).await
        };
        assert_conf_eq(result.confidence, Some(1.0));
        assert_eq!(result.source, ConfidenceSource::Deterministic);
        let Value::Text(new_id) = &result.value else {
            panic!("not id")
        };
        let mut reloaded = open_store(&store);
        let entries = reloaded.export_entries();
        assert_eq!(entries.len(), 3);
        let replaced = find_entry(&entries, new[i]);
        assert_eq!(&replaced.id, new_id);
        assert_eq!(replaced.category.as_deref(), Some(cats[i]));
        assert!(matches!(replaced.source, KnowledgeSource::Direct));
        assert_conf_eq(replaced.confidence, expected[i]);
        let err = reloaded.open(&ids[i], 100).unwrap_err();
        assert!(matches!(&err, RuntimeError::FlowError(m) if m.contains(new_id.as_str())));
    }
}

#[tokio::test]
async fn knowledge_query_list_and_open_use_stored_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, store) = store_path(&tmp, "store");
    let mut seed = open_store(&store);
    learn(&mut seed, "knownprog marker alpha fact", Some(0.6));
    learn(&mut seed, "unknownprog marker alpha fact", None);
    drop(seed);

    let source = agent_source(&store, "  on query(q: Text)\n    give report(knowledge.query(query: q, max_tokens: 1000))\n  on list(q: Text)\n    refs = knowledge.list(query: q, limit: 5)\n    when refs.sure -> give \"LIST_SURE\"\n    else -> give \"LIST_ELSE:{refs}\"\n  on list_field(q: Text)\n    refs = knowledge.list(query: q, limit: 1)\n    give report(refs[0].confidence)\n  on open(q: Text)\n    refs = knowledge.list(query: q, limit: 1)\n    give report(knowledge.open(id: refs[0].id, max_tokens: 1000))\n");
    for (event, query, expected, confidence) in [
        ("query", "knownprog", "UNSURE:", Some(0.6)),
        ("query", "unknownprog", "ELSE:", None),
        ("list", "unknownprog", "LIST_ELSE:", None),
        ("list_field", "unknownprog", "ELSE:()", None),
        ("open", "knownprog", "UNSURE:", Some(0.6)),
        ("open", "unknownprog", "ELSE:", None),
    ] {
        let params = text_params(&[("q", query, Some(1.0))]);
        let result = dispatch_event(&source, event, params).await;
        assert_starts(&result, expected, confidence);
    }
}

#[tokio::test]
async fn spawn_with_knowledge_cap_preserves_unknown_and_zero() {
    let tmp = TempDir::new().unwrap();
    let (_, parent_store) = store_path(&tmp, "parent");
    let (_, child_store) = store_path(&tmp, "child");
    let mut parent = open_store(&parent_store);
    for (content, confidence) in [
        ("TASKS high marker fact", Some(1.0)),
        ("TASKS low marker fact", Some(0.5)),
        ("TASKS zero marker fact", Some(0.0)),
        ("TASKS unknown marker fact", None),
    ] {
        parent
            .learn_direct_with_confidence(content, Some("TASKS"), confidence)
            .unwrap();
    }
    drop(parent);

    let source = format!("agent worker\n  knowledge store: \"{child_store}\"\n  on start\n    say \"worker up\"\n  if stuck for 3 turns\n    escalate to human\n\nagent parent\n  knowledge store: \"{parent_store}\"\n  on start\n    spawn worker as \"worker_1\"\n      with knowledge where category == \"TASKS\"\n      with confidence_cap: 0.8\n\nfn main\n  spawn parent as \"p\"\n");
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
    assert_conf_eq(stored_conf(&entries, "high marker"), Some(0.8));
    assert_conf_eq(stored_conf(&entries, "low marker"), Some(0.5));
    assert_conf_eq(stored_conf(&entries, "zero marker"), Some(0.0));
    assert_conf_eq(stored_conf(&entries, "unknown marker"), None);
    let unknown = child.recall("unknown", 1000);
    assert!(format!("{}", unknown.value).contains("unknown marker"));
    assert!(unknown.confidence.is_none() && unknown.source == ConfidenceSource::Unknown);
    assert_conf_eq(child.recall("zero", 1000).confidence, Some(0.0));
    let all = child.recall("TASKS", 1000);
    assert!(format!("{}", all.value).contains("unknown marker"));
    assert_conf_eq(all.confidence, Some(0.0));
    let parent_entries = open_store(&parent_store).export_entries();
    assert_conf_eq(stored_conf(&parent_entries, "high marker"), Some(1.0));
    assert_conf_eq(stored_conf(&parent_entries, "unknown marker"), None);
}

#[test]
fn same_text_learned_again_keeps_more_certain_confidence() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = store_path(&tmp, "store");
    let mut store = open_store(&path);
    for (content, first, second) in [
        ("lowhigh fact", Some(0.3), Some(1.0)),
        ("highlow fact", Some(1.0), Some(0.3)),
        ("unknownknown fact", None, Some(0.6)),
        ("knownunknown fact", Some(0.6), None),
    ] {
        learn(&mut store, content, first);
        learn(&mut store, content, second);
    }
    for c in [Some(0.3), Some(1.0)] {
        let r = store.learn_from_interaction_with_confidence("q", "same answer", c, None);
        assert!(r.is_ok());
    }
    learn(&mut store, "importmark fact", Some(0.4));
    let imported = vec![knowledge_entry("importmark fact", Some(0.9))];
    assert_eq!(store.merge_imported(imported).unwrap(), 0);
    store
        .merge_imported(vec![knowledge_entry("importmark fact", Some(0.2))])
        .unwrap();

    for (old, target, initial, replacement) in [
        ("old1 fact", "target1 fact", Some(0.4), Some(0.9)),
        ("old2 fact", "target2 fact", Some(0.9), Some(0.2)),
    ] {
        learn(&mut store, old, Some(1.0));
        learn(&mut store, target, initial);
        let old_id = entry_id(&store, old);
        let target_id = entry_id(&store, target);
        assert_eq!(
            store
                .supersede_with_confidence(&old_id, target, replacement)
                .unwrap(),
            target_id
        );
    }

    let reloaded = open_store(&path);
    let expected = [
        ("lowhigh", Some(1.0)),
        ("highlow", Some(1.0)),
        ("unknownknown", Some(0.6)),
        ("knownunknown", Some(0.6)),
        ("importmark", Some(0.9)),
        ("target1", Some(0.9)),
        ("target2", Some(0.9)),
    ];
    for store in [&store, &reloaded] {
        let entries = store.export_entries();
        for (marker, confidence) in expected {
            assert_conf_eq(stored_conf(&entries, marker), confidence);
        }
        let interaction = find_entry(&entries, "same answer");
        assert_conf_eq(interaction.confidence, Some(1.0));
        assert_conf_eq(source_conf(interaction), Some(1.0));
    }
}
