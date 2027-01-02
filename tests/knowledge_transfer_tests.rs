// FORGE knowledge transfer integration tests (issue #167)
// Tests the toolkit agent knowledge transfer pipeline:
//   parent export_by_category → confidence cap → merge_imported → child recall

use std::sync::Arc;

use tempfile::TempDir;

use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::portability::{build_package, prepare_imported_entries, AgentSchema};
use forge::runtime::confidence::{combine_confidence, Value};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::knowledge_store::{KnowledgeEntry, KnowledgeSource, KnowledgeStore};

// ── Helper ──────────────────────────────────────────────────

fn make_entry(content: &str, confidence: f32, category: &str) -> KnowledgeEntry {
    KnowledgeEntry {
        id: uuid::Uuid::new_v4().to_string(),
        content: content.to_string(),
        source: KnowledgeSource::Direct,
        confidence: Some(confidence),
        category: Some(category.to_string()),
        superseded_by: None,
        project_id: None,
        created_at: chrono::Utc::now(),
        last_accessed: chrono::Utc::now(),
        access_count: 0,
        success_associations: 0,
    }
}

// ── Tests ───────────────────────────────────────────────────

#[test]
fn export_by_category_with_confidence_cap() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("parent").to_string_lossy().to_string();

    let mut parent = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    parent
        .learn_direct("FORGE tasks use task keyword", Some("TASKS"), Some(1.0))
        .unwrap();
    parent
        .learn_direct("FORGE flows use flow keyword", Some("FLOWS"), Some(1.0))
        .unwrap();
    parent
        .learn_direct("FORGE agents use agent keyword", Some("AGENTS"), Some(1.0))
        .unwrap();
    parent
        .learn_direct(
            "Another TASKS fact about gives clause",
            Some("TASKS"),
            Some(1.0),
        )
        .unwrap();

    // Export only TASKS category
    let mut transferred = parent.export_by_category("TASKS");
    assert_eq!(transferred.len(), 2);

    // Apply confidence cap (mirrors executor.rs logic)
    let cap = 0.8;
    for entry in &mut transferred {
        entry.confidence = combine_confidence(entry.confidence, Some(cap));
        entry.source = KnowledgeSource::AgentTransfer {
            source_agent: "parent".to_string(),
        };
    }

    // All entries should be capped
    assert!(transferred
        .iter()
        .all(|e| matches!(e.confidence, Some(c) if c <= cap)));

    // Merge into child store
    let child_path = tmp.path().join("child").to_string_lossy().to_string();
    let mut child = KnowledgeStore::new(&child_path, Some(100), None).unwrap();
    let added = child.merge_imported(transferred).unwrap();
    assert_eq!(added, 2);
    assert_eq!(child.entry_count(), 2);

    // Child should be able to recall TASKS knowledge
    let result = child.recall("FORGE tasks", 1000);
    assert!(
        matches!(result.confidence, Some(c) if c > 0.0),
        "child should recall transferred knowledge"
    );
    let text = format!("{}", result.value);
    assert!(
        text.contains("task"),
        "recalled text should contain task content"
    );
}

#[test]
fn merge_preserves_category_and_agent_transfer_source() {
    let tmp = TempDir::new().unwrap();

    // Create entries tagged as AgentTransfer
    let mut entries = vec![
        make_entry("FORGE task declaration pattern", 0.8, "TASKS"),
        make_entry("FORGE flow pipeline stages", 0.7, "FLOWS"),
    ];
    for entry in &mut entries {
        entry.source = KnowledgeSource::AgentTransfer {
            source_agent: "forge_sensei".to_string(),
        };
    }

    let store_path = tmp.path().join("child").to_string_lossy().to_string();
    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    store.merge_imported(entries).unwrap();

    // Verify category preserved
    let tasks = store.export_by_category("TASKS");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].category.as_deref(), Some("TASKS"));

    // Verify source preserved
    match &tasks[0].source {
        KnowledgeSource::AgentTransfer { source_agent } => {
            assert_eq!(source_agent, "forge_sensei");
        }
        other => panic!("expected AgentTransfer source, got {:?}", other),
    }

    let flows = store.export_by_category("FLOWS");
    assert_eq!(flows.len(), 1);
}

#[test]
fn full_transfer_cycle_seed_export_cap_merge_recall() {
    let tmp = TempDir::new().unwrap();

    // 1. Parent seeds categorized knowledge
    let parent_path = tmp.path().join("parent").to_string_lossy().to_string();
    let mut parent = KnowledgeStore::new(&parent_path, Some(1000), None).unwrap();

    parent
        .learn_direct(
            "FORGE basic task declaration pattern. A task is the primary compute unit. Syntax: task name needs params gives ReturnType do body",
            Some("TASKS"),
            Some(1.0),
        )
        .unwrap();
    parent
        .learn_direct(
            "FORGE task with reason primitive. Tasks can call reason for LLM inference: result = reason \"prompt\"",
            Some("TASKS"),
            Some(1.0),
        )
        .unwrap();
    parent
        .learn_direct(
            "FORGE flow declaration pattern. Flows are multi-stage pipelines: flow name needs params gives ReturnType with stage declarations",
            Some("FLOWS"),
            Some(1.0),
        )
        .unwrap();
    parent
        .learn_direct(
            "FORGE agent handler pattern. Agents respond to events via on handlers: on event_name(params) body",
            Some("AGENTS"),
            Some(1.0),
        )
        .unwrap();

    // 2. Export TASKS only (simulates spawn with knowledge where category == "TASKS")
    let mut transferred = parent.export_by_category("TASKS");
    assert_eq!(
        transferred.len(),
        2,
        "should export exactly 2 TASKS entries"
    );

    // 3. Apply confidence cap (simulates confidence_cap: 0.8)
    for entry in &mut transferred {
        entry.confidence = combine_confidence(entry.confidence, Some(0.8));
        entry.source = KnowledgeSource::AgentTransfer {
            source_agent: "forge_sensei".to_string(),
        };
    }

    // 4. Merge into child's knowledge store
    let child_path = tmp.path().join("child").to_string_lossy().to_string();
    let mut child = KnowledgeStore::new(&child_path, Some(1000), None).unwrap();
    let added = child.merge_imported(transferred).unwrap();
    assert_eq!(added, 2);

    // 5. Child recalls TASKS knowledge
    let result = child.recall("FORGE task declaration needs gives", 2000);
    assert!(
        matches!(result.confidence, Some(c) if c > 0.0),
        "child should find relevant TASKS knowledge"
    );
    let text = format!("{}", result.value);
    assert!(
        text.contains("task") && text.contains("compute unit"),
        "recall should return task declaration pattern, got: {}",
        text
    );

    // 6. Verify FLOWS and AGENTS were NOT transferred
    let flows = child.export_by_category("FLOWS");
    assert!(flows.is_empty(), "FLOWS should not be in child store");
    let agents = child.export_by_category("AGENTS");
    assert!(agents.is_empty(), "AGENTS should not be in child store");

    // 7. Simulate child learning (feedback loop)
    child
        .learn_direct(
            "Generated task pattern: task greet needs name: Text gives Text do give \"Hello {name}\"",
            Some("TASKS"),
            Some(1.0),
        )
        .unwrap();
    assert_eq!(child.entry_count(), 3);

    // 8. Export child's learned insight back (simulates LearnedInsight → parent absorbs)
    let feedback = child.export_filtered(|e| e.content.contains("Generated task pattern"));
    assert_eq!(feedback.len(), 1);

    let before = parent.entry_count();
    parent.merge_imported(feedback).unwrap();
    assert_eq!(
        parent.entry_count(),
        before + 1,
        "parent should absorb child's learned insight"
    );
}

// ── #538: the filter is an expression evaluated at spawn ────

/// Run a program whose parent spawns a child while filtering on
/// `with knowledge where <filter>`, and return the child's transferred entries.
/// The parent seeds one TASKS and one FLOWS entry and binds `topic` to
/// `topic_value`, so only the filter form under test decides what the child gets.
async fn entries_after_spawn_with_filter(
    filter: &str,
    topic_value: &str,
) -> Result<Vec<KnowledgeEntry>, forge::runtime::executor::RuntimeError> {
    let tmp = TempDir::new().unwrap();
    // Forward slashes: a Windows `\` in a FORGE template string is an escape.
    let parent_path = tmp
        .path()
        .join("parent")
        .to_string_lossy()
        .replace('\\', "/");
    let child_path = tmp
        .path()
        .join("child")
        .to_string_lossy()
        .replace('\\', "/");

    let source = format!(
        r#"
agent worker
  memory
    topic: Text
  knowledge store: "{child_path}"
  on start
    say "worker up"

  if stuck for 3 turns
    escalate to human

agent parent
  memory
    topic: Text
  knowledge store: "{parent_path}"
  on start
    learn "TASKS fact: tasks use the task keyword" category: "TASKS"
    learn "FLOWS fact: flows use the flow keyword" category: "FLOWS"
    topic = {topic_value}
    spawn worker as "worker_1"
      with knowledge where {filter}

fn main
  spawn parent as "p"
"#
    );

    let program = forge::parser::parse(&source).expect("parse failed");
    let mock = MockProvider::new("mock").with_default("mock response");
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(mock));
    let executor = TaskExecutor::new(program, Arc::new(registry), None);
    executor.run().await?;

    // The transfer is written to the child's declared store during the spawn
    // statement, so the file is complete when `run` returns.
    Ok(KnowledgeStore::new(&child_path, None, None)
        .unwrap()
        .export_entries())
}

async fn assert_only_tasks_transferred(filter: &str) {
    let entries = entries_after_spawn_with_filter(filter, r#""TASKS""#)
        .await
        .expect("program should run");
    assert_eq!(
        entries.len(),
        1,
        "filter `{filter}` must transfer exactly the TASKS entry, got: {:?}",
        entries
            .iter()
            .map(|e| (e.content.as_str(), e.category.as_deref()))
            .collect::<Vec<_>>()
    );
    assert_eq!(entries[0].category.as_deref(), Some("TASKS"));
    assert!(
        entries[0].content.contains("TASKS fact"),
        "got: {}",
        entries[0].content
    );
}

#[tokio::test]
async fn spawn_knowledge_filter_literal_is_evaluated_at_spawn() {
    assert_only_tasks_transferred(r#"category == "TASKS""#).await;
}

#[tokio::test]
async fn spawn_knowledge_filter_ident_is_evaluated_at_spawn() {
    assert_only_tasks_transferred("category == topic").await;
}

#[tokio::test]
async fn spawn_knowledge_filter_interpolation_is_evaluated_at_spawn() {
    assert_only_tasks_transferred(r#"category == "{topic}""#).await;
}

#[tokio::test]
async fn spawn_knowledge_filter_non_text_is_a_type_error() {
    let err = entries_after_spawn_with_filter("category == topic", "42")
        .await
        .expect_err("a Number category must fail the spawn, not filter silently");
    assert!(
        matches!(
            &err,
            forge::runtime::executor::RuntimeError::TypeError { expected, .. } if expected == "Text"
        ),
        "expected a Text type error, got: {err:?}"
    );
}

#[tokio::test]
async fn second_spawn_skips_a_transferred_entry_the_child_superseded() {
    let tmp = TempDir::new().unwrap();
    let parent_path = tmp
        .path()
        .join("parent")
        .to_string_lossy()
        .replace('\\', "/");
    let child_path = tmp
        .path()
        .join("child")
        .to_string_lossy()
        .replace('\\', "/");
    let mut parent_store = KnowledgeStore::new(&parent_path, Some(100), None).unwrap();
    parent_store
        .learn_direct("OLDONLY transferred fact", Some("TASKS"), Some(1.0))
        .unwrap();
    let old_id = parent_store.export_entries()[0].id.clone();
    drop(parent_store);

    let source = format!(
        r#"
event ChildReady
  n: Number

agent child
  knowledge store: "{child_path}"
  on start
    old_refs = knowledge.list(query: "OLDONLY", limit: 5)
    new_refs = knowledge.list(query: "NEWONLY", limit: 5)
    say "CHILD-OLD:{{old_refs.length}}:NEW:{{new_refs.length}}"
    if old_refs.length > 0
      old_id = old_refs[0].id
      current = knowledge.supersede(id: old_id, content: "NEWONLY transferred fact")
      say "SUPERSEDED:{{current}}"
      emit ChildReady(n: 1)

agent parent
  knowledge store: "{parent_path}"
  subscribe ChildReady
  on start
    spawn child as "kid_1"
      with knowledge where category == "TASKS"
  on ChildReady(n: Number)
    spawn child as "kid_2"
      with knowledge where category == "TASKS"
    retire

system transfer
  use
    p: parent
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let mock = MockProvider::new("mock").with_default("mock response");
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(mock));
    let executor = TaskExecutor::new(program, Arc::new(registry), None).with_stdout_echo(false);
    executor.run().await.expect("program should run");

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|line| line == "CHILD-OLD:0:NEW:1"),
        "the second spawn must see only the new text: {outputs:?}"
    );

    let mut child = KnowledgeStore::new(&child_path, Some(100), None).unwrap();
    let exported = child.export_entries();
    assert_eq!(
        exported.len(),
        1,
        "only the replacement may be current: {:?}",
        exported
            .iter()
            .map(|e| (&e.id, &e.content))
            .collect::<Vec<_>>()
    );
    assert_eq!(exported[0].content, "NEWONLY transferred fact");
    let current_id = exported[0].id.clone();
    match child.list("OLDONLY", 5).value {
        Value::List(items) => assert!(items.is_empty(), "old text must not be listed: {items:?}"),
        other => panic!("expected a list, got: {other:?}"),
    }
    assert_eq!(child.recall("OLDONLY", 1000).confidence, Some(0.0));
    match child.open(&old_id, 100).unwrap_err() {
        forge::runtime::executor::RuntimeError::FlowError(message) => {
            assert!(message.contains(&current_id), "{message}");
        }
        other => panic!("expected FlowError, got: {other:?}"),
    }
    match child
        .supersede(&old_id, "another fact", Some(1.0))
        .unwrap_err()
    {
        forge::runtime::executor::RuntimeError::FlowError(message) => {
            assert!(message.contains(&current_id), "{message}");
        }
        other => panic!("expected FlowError, got: {other:?}"),
    }
}

#[test]
fn transfer_export_and_merge_skip_superseded_entries() {
    let tmp = TempDir::new().unwrap();
    let parent_path = tmp.path().join("parent").to_string_lossy().to_string();
    let mut parent = KnowledgeStore::new(&parent_path, Some(100), None).unwrap();
    parent
        .learn_direct("OLDONLY task fact", Some("TASKS"), Some(1.0))
        .unwrap();
    let old_id = parent.export_entries()[0].id.clone();
    parent
        .supersede(&old_id, "NEWONLY task fact", Some(1.0))
        .unwrap();

    let transferred = parent.export_by_category("TASKS");
    assert_eq!(transferred.len(), 1);
    assert_eq!(transferred[0].content, "NEWONLY task fact");

    let child_path = tmp.path().join("child").to_string_lossy().to_string();
    let mut child = KnowledgeStore::new(&child_path, Some(100), None).unwrap();
    assert_eq!(child.merge_imported(transferred).unwrap(), 1);
    assert_eq!(child.entry_count(), 1);
    assert_eq!(child.recall("OLDONLY", 1000).confidence, Some(0.0));
    assert!(format!("{}", child.recall("NEWONLY", 1000).value).contains("NEWONLY task fact"));
}

#[test]
fn prepare_imported_entries_clears_superseded_links_and_assigns_new_ids() {
    let mut source = make_entry("imported text", 0.9, "TASKS");
    let source_id = source.id.clone();
    source.superseded_by = Some("dangling-id".to_string());
    let schema = AgentSchema {
        fields: vec![],
        knowledge_config: None,
    };
    let pkg = build_package("a", "a-001", None, schema, vec![source]);

    let prepared = prepare_imported_entries(&pkg, 1.0);
    assert_eq!(prepared.len(), 1);
    assert_ne!(prepared[0].id, source_id);
    assert_ne!(prepared[0].id, "dangling-id");
    assert!(prepared[0].superseded_by.is_none());
    assert!(prepared[0].is_current());
}
