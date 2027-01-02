// FORGE knowledge store integration tests
// Tests the full pipeline: parse → check → runtime for knowledge/recall/learn.

use tempfile::TempDir;

use forge::ast::{Expr, TemplatePart, TopLevel};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::knowledge_store::KnowledgeStore;

// ── Knowledge Store Unit-Level Integration ──────────────────────────

#[test]
fn knowledge_persists_across_restarts() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    // Session 1: learn facts
    {
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_direct(
                "FORGE is a language for oracle-augmented computation",
                None,
                Some(1.0),
            )
            .unwrap();
        store
            .learn_direct("Agents are first-class in FORGE", None, Some(1.0))
            .unwrap();
        store
            .learn_from_interaction(
                "What is FORGE?",
                "A language for AI agents",
                Some(0.95),
                None,
            )
            .unwrap();
        assert_eq!(store.entry_count(), 3);
    }

    // Session 2: reload and verify
    {
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(store.entry_count(), 3);

        let result = store.recall("FORGE language", 1000);
        assert!(
            matches!(result.confidence, Some(c) if c > 0.0),
            "recall should find persisted entries"
        );

        let text = format!("{}", result.value);
        assert!(
            text.contains("FORGE"),
            "recalled text should contain 'FORGE', got: {}",
            text
        );
    }
}

#[test]
fn recall_respects_token_budget() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(1000), None).unwrap();

    // Insert many entries with the search term
    for i in 0..50 {
        store
            .learn_direct(
                &format!(
                    "Fact number {} about Rust programming language and systems design",
                    i
                ),
                None,
                Some(1.0),
            )
            .unwrap();
    }

    // Very small budget — should only return a few entries
    let small = store.recall("Rust programming", 20);
    let small_text = format!("{}", small.value);

    // Large budget — should return more entries
    let large = store.recall("Rust programming", 5000);
    let large_text = format!("{}", large.value);

    assert!(
        large_text.len() >= small_text.len(),
        "larger budget should return at least as much text"
    );
}

#[test]
fn max_entries_evicts_lru() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(5), None).unwrap();

    // Fill to capacity
    store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
    store.learn_direct("beta fact", None, Some(1.0)).unwrap();
    store.learn_direct("gamma fact", None, Some(1.0)).unwrap();
    store.learn_direct("delta fact", None, Some(1.0)).unwrap();
    store.learn_direct("epsilon fact", None, Some(1.0)).unwrap();
    assert_eq!(store.entry_count(), 5);

    // Access "alpha" so it's recently accessed
    let _ = store.recall("alpha", 1000);

    // Add one more — should evict LRU (beta, since alpha was just accessed)
    store.learn_direct("zeta fact", None, Some(1.0)).unwrap();
    assert_eq!(store.entry_count(), 5);

    // Alpha should still be findable (it was recently accessed)
    let result = store.recall("alpha", 1000);
    let text = format!("{}", result.value);
    assert!(
        text.contains("alpha"),
        "recently accessed entry should survive eviction"
    );
}

#[test]
fn learn_from_document_creates_entries() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    // Create a test document
    let doc_path = tmp.path().join("test_doc.md");
    std::fs::write(
        &doc_path,
        "# FORGE Reference\n\nFORGE is a programming language for oracle-augmented computation.\n\nAgents are first-class primitives with memory and lifecycle.\n\nThe recall keyword retrieves from knowledge stores.",
    )
    .unwrap();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    let count = store
        .learn_from_document(doc_path.to_str().unwrap())
        .expect("document ingestion should succeed");

    assert!(count > 0, "should create at least one entry from document");
    assert_eq!(store.entry_count(), count);

    // Recall should find document content
    let result = store.recall("recall keyword knowledge", 1000);
    assert!(
        matches!(result.confidence, Some(c) if c > 0.0),
        "should find relevant content from ingested document"
    );
}

#[test]
fn learn_from_missing_document_returns_error() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    let result = store.learn_from_document("/nonexistent/path/doc.md");

    match result {
        Err(forge::runtime::executor::RuntimeError::Unsupported(message)) => {
            let expected = format!(
                "failed to read document '/nonexistent/path/doc.md': {}",
                std::fs::read_to_string("/nonexistent/path/doc.md").unwrap_err()
            );
            assert_eq!(message, expected);
        }
        other => panic!("missing document should return Unsupported, got: {other:?}"),
    }
}

#[test]
fn empty_store_recall_returns_zero_confidence() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    let result = store.recall("anything", 1000);

    assert_eq!(result.confidence, Some(0.0));
    let text = format!("{}", result.value);
    assert!(text.is_empty(), "empty store should return empty text");
}

#[test]
fn interaction_learning_tracks_source() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    store
        .learn_from_interaction(
            "How do I search GPUs?",
            "Use vastai search offers",
            Some(0.85),
            None,
        )
        .unwrap();

    let result = store.recall("search GPUs vastai", 1000);
    assert!(matches!(result.confidence, Some(c) if c > 0.0));

    let text = format!("{}", result.value);
    assert!(text.contains("vastai"), "should recall interaction content");
}

// ── Category and Filtered Export Tests ────────────────────────────

#[test]
fn categorized_learn_and_export_by_category() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    store
        .learn_direct(
            "FORGE uses indentation for blocks",
            Some("SYNTAX"),
            Some(1.0),
        )
        .unwrap();
    store
        .learn_direct("Tasks are pure functions", Some("TASKS"), Some(1.0))
        .unwrap();
    store
        .learn_direct(
            "Flows execute stages in parallel waves",
            Some("FLOWS"),
            Some(1.0),
        )
        .unwrap();
    store
        .learn_direct("Keywords are lowercase", Some("SYNTAX"), Some(1.0))
        .unwrap();

    let syntax = store.export_by_category("SYNTAX");
    assert_eq!(syntax.len(), 2);
    assert!(syntax
        .iter()
        .all(|e| e.category.as_deref() == Some("SYNTAX")));

    let tasks = store.export_by_category("TASKS");
    assert_eq!(tasks.len(), 1);

    let flows = store.export_by_category("FLOWS");
    assert_eq!(flows.len(), 1);

    // Non-existent category returns empty
    let empty = store.export_by_category("NONEXISTENT");
    assert!(empty.is_empty());
}

#[test]
fn export_above_confidence_filters_correctly() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    store
        .learn_direct("high confidence fact", None, Some(1.0))
        .unwrap(); // confidence 1.0
    store
        .learn_from_interaction("Q?", "A", Some(0.9), None)
        .unwrap();
    store
        .learn_from_interaction("Q2?", "A2", Some(0.5), None)
        .unwrap();
    store
        .learn_from_interaction("Q3?", "A3", Some(0.3), None)
        .unwrap();

    let high = store.export_above_confidence(0.9);
    assert_eq!(high.len(), 2); // 1.0 and 0.9

    let medium = store.export_above_confidence(0.5);
    assert_eq!(medium.len(), 3); // 1.0, 0.9, 0.5

    let all = store.export_above_confidence(0.0);
    assert_eq!(all.len(), 4);
}

#[test]
fn export_filtered_with_custom_predicate() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    store
        .learn_direct("Rust fact", Some("SYNTAX"), Some(1.0))
        .unwrap();
    store
        .learn_direct("Python fact", Some("SYNTAX"), Some(1.0))
        .unwrap();
    store
        .learn_direct("Uncategorized fact", None, Some(1.0))
        .unwrap();

    // Filter by content containing "Rust"
    let rust_only = store.export_filtered(|e| e.content.contains("Rust"));
    assert_eq!(rust_only.len(), 1);
    assert!(rust_only[0].content.contains("Rust"));
}

#[test]
fn category_persists_across_restarts() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    {
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_direct("persistent categorized fact", Some("AGENTS"), Some(1.0))
            .unwrap();
        store
            .learn_direct("uncategorized fact", None, Some(1.0))
            .unwrap();
    }

    // Reload
    let store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
    let agents = store.export_by_category("AGENTS");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].content, "persistent categorized fact");
    assert_eq!(agents[0].category.as_deref(), Some("AGENTS"));
}

#[test]
fn uncategorized_entries_excluded_from_category_export() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    store.learn_direct("no category", None, Some(1.0)).unwrap();
    store
        .learn_direct("has category", Some("SYNTAX"), Some(1.0))
        .unwrap();

    let syntax = store.export_by_category("SYNTAX");
    assert_eq!(syntax.len(), 1);
    assert_eq!(syntax[0].content, "has category");

    // All entries still exported with export_entries
    assert_eq!(store.export_entries().len(), 2);
}

// ── Categorized Interaction and Document Tests (#85) ────────────

#[test]
fn learn_from_interaction_with_category() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    store
        .learn_from_interaction("What is FORGE?", "A language for agents", Some(0.9), None)
        .unwrap();
    store
        .learn_from_interaction(
            "How do boundaries work?",
            "Server boundary",
            Some(0.85),
            Some("BOUNDARY"),
        )
        .unwrap();

    let boundary = store.export_by_category("BOUNDARY");
    assert_eq!(boundary.len(), 1);
    assert_eq!(boundary[0].category.as_deref(), Some("BOUNDARY"));
    assert!(boundary[0].content.contains("boundaries"));

    // Uncategorized interaction excluded from category export
    assert_eq!(store.export_entries().len(), 2);
}

#[test]
fn learn_from_document_with_category() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("knowledge").to_string_lossy().to_string();
    let doc_path = tmp.path().join("test.txt");
    std::fs::write(
        &doc_path,
        "This is a test document for categorized learning.",
    )
    .unwrap();

    let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

    let count = store
        .learn_from_document_categorized(doc_path.to_str().unwrap(), "DOCS")
        .unwrap();
    assert!(count > 0);

    let docs = store.export_by_category("DOCS");
    assert_eq!(docs.len(), count);
    assert!(docs.iter().all(|e| e.category.as_deref() == Some("DOCS")));
}

// ── Per-repo store scoping (issue #359 / T8.4) ──────────────────────

/// Two project_ids sharing the same root must produce isolated entries:
/// repo A's writes are invisible to repo B's recall, and vice versa.
/// This is the core correctness property the issue calls out — a single
/// process serving multiple repos must not leak PR-decision lessons across
/// repo boundaries.
#[test]
fn two_project_ids_isolated() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("knowledge").to_string_lossy().to_string();

    // Each repo's entry uses a unique keyword the other repo never sees.
    {
        let mut store_a =
            KnowledgeStore::new_scoped(&root, Some("repo-a"), Some(100), None).unwrap();
        store_a
            .learn_direct(
                "ALPHATOKEN exclusively belongs to repo-a's history",
                None,
                Some(1.0),
            )
            .unwrap();
    }
    {
        let mut store_b =
            KnowledgeStore::new_scoped(&root, Some("repo-b"), Some(100), None).unwrap();
        store_b
            .learn_direct(
                "BETATOKEN exclusively belongs to repo-b's history",
                None,
                Some(1.0),
            )
            .unwrap();
    }

    // Reopen each scope. A recall for the OTHER repo's exclusive token must
    // return zero confidence — neither path-isolation nor the recall filter
    // should let the foreign entry through.
    let mut store_a = KnowledgeStore::new_scoped(&root, Some("repo-a"), Some(100), None).unwrap();
    assert!(
        matches!(store_a.recall("ALPHATOKEN", 1000).confidence, Some(c) if c > 0.0),
        "repo-a should recall its own ALPHATOKEN entry"
    );
    assert_eq!(
        store_a.recall("BETATOKEN", 1000).confidence,
        Some(0.0),
        "repo-a must not see repo-b's BETATOKEN entry"
    );

    let mut store_b = KnowledgeStore::new_scoped(&root, Some("repo-b"), Some(100), None).unwrap();
    assert!(
        matches!(store_b.recall("BETATOKEN", 1000).confidence, Some(c) if c > 0.0),
        "repo-b should recall its own BETATOKEN entry"
    );
    assert_eq!(
        store_b.recall("ALPHATOKEN", 1000).confidence,
        Some(0.0),
        "repo-b must not see repo-a's ALPHATOKEN entry"
    );
}

/// Filesystem-level isolation: scoped stores must persist under
/// `{root}/{project_id}/knowledge.json`, not at the unscoped legacy path.
#[test]
fn scoped_store_writes_to_project_subdirectory() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("ks").to_string_lossy().to_string();

    {
        let mut store =
            KnowledgeStore::new_scoped(&root, Some("ncmlabs-forge"), Some(100), None).unwrap();
        store
            .learn_direct("scoped persistence check", None, Some(1.0))
            .unwrap();
    }

    let scoped_json = tmp.path().join("ks/ncmlabs-forge/knowledge.json");
    let legacy_json = tmp.path().join("ks/knowledge.json");
    assert!(
        scoped_json.exists(),
        "scoped store must persist at {}",
        scoped_json.display()
    );
    assert!(
        !legacy_json.exists(),
        "scoped store must NOT write to the legacy unscoped path {}",
        legacy_json.display()
    );
}

/// `project_id = None` keeps the pre-#359 layout exactly: writes land at
/// `{root}/knowledge.json` with no subdirectory. This is the contract the
/// existing 3-arg `new()` constructor preserves.
#[test]
fn none_project_id_uses_legacy_layout() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("ks").to_string_lossy().to_string();

    {
        let mut store = KnowledgeStore::new(&root, Some(100), None).unwrap();
        store
            .learn_direct("legacy layout check", None, Some(1.0))
            .unwrap();
    }

    let legacy_json = tmp.path().join("ks/knowledge.json");
    assert!(
        legacy_json.exists(),
        "unscoped store must persist at the legacy {} path",
        legacy_json.display()
    );
}

/// Defensive recall filter: even if a scoped store somehow loads entries
/// tagged for a different project (e.g. via a mis-configured import or a
/// hand-edited JSON file), recall must drop them. Path-isolation is the
/// primary defence; this filter guards the case where path-isolation is
/// bypassed.
#[test]
fn recall_filters_entries_with_mismatched_project_id() {
    use forge::runtime::knowledge_store::{KnowledgeEntry, KnowledgeSource};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("ks").to_string_lossy().to_string();

    let mut store = KnowledgeStore::new_scoped(&root, Some("repo-a"), Some(100), None).unwrap();
    store
        .learn_direct("NATIVEAKEY belongs to repo-a", None, Some(1.0))
        .unwrap();

    // Inject an entry tagged for a different project via merge_imported,
    // which preserves the original project_id. Path-isolation can't help
    // here — the contamination is in-memory and on-disk for this scope.
    let foreign = vec![KnowledgeEntry {
        id: uuid::Uuid::new_v4().to_string(),
        content: "FOREIGNBKEY snuck in from repo-b".to_string(),
        source: KnowledgeSource::Direct,
        confidence: Some(1.0),
        category: None,
        superseded_by: None,
        project_id: Some("repo-b".to_string()),
        created_at: chrono::Utc::now(),
        last_accessed: chrono::Utc::now(),
        access_count: 0,
        success_associations: 0,
    }];
    store.merge_imported(foreign).unwrap();

    // A query that ONLY matches the foreign entry must score zero — the
    // filter has to drop it before scoring or recall would leak the content.
    let result = store.recall("FOREIGNBKEY snuck", 1000);
    assert_eq!(
        result.confidence,
        Some(0.0),
        "scoped recall must drop entries whose project_id differs from the store's scope"
    );

    // But native content is still recallable.
    assert!(
        matches!(store.recall("NATIVEAKEY", 1000).confidence, Some(c) if c > 0.0),
        "scoped recall must still surface entries that match the store's scope"
    );
}

/// Parser smoke test (#359 / T8.4): the new optional `project_id:` clause in
/// a `knowledge store:` block must parse, populate `KnowledgeDecl::project_id`,
/// and accept both literal-Text values (resolvable at config-extraction time)
/// and identifier expressions (T8.5's per-event resolution use case).
#[test]
fn parser_accepts_project_id_clause_in_knowledge_block() {
    let source = r#"
agent scoped_agent
  knowledge store: ".forge-knowledge/test"
    project_id: "literal-repo-slug"
    max_entries: 100

  on ping
    learn "ack"
"#;
    let program = forge::parser::parse(source).expect("parse with literal project_id");
    let agent = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a),
            _ => None,
        })
        .expect("agent decl");
    let kd = agent.knowledge.as_ref().expect("knowledge decl");
    let pid_expr = kd.node.project_id.as_ref().expect("project_id parsed");
    match &pid_expr.node {
        Expr::Template(parts) => {
            let text: String = parts
                .iter()
                .filter_map(|p| match &p.node {
                    TemplatePart::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "literal-repo-slug");
        }
        other => panic!(
            "expected Template expr for literal project_id, got {:?}",
            other
        ),
    }

    // Forward-compat: T8.5 will inject `memory.repo_slug`. The grammar accepts
    // any expression here so the same .forge syntax works once T8.5 lands —
    // T8.4 just doesn't resolve non-literal expressions yet.
    let dynamic_source = r#"
agent dyn_agent
  memory
    repo_slug: Text
  knowledge store: ".forge-knowledge/test"
    project_id: memory.repo_slug

  on ping
    learn "ack"
"#;
    let program =
        forge::parser::parse(dynamic_source).expect("parse with member-access project_id");
    let agent = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a),
            _ => None,
        })
        .expect("agent decl");
    assert!(
        agent
            .knowledge
            .as_ref()
            .and_then(|kd| kd.node.project_id.as_ref())
            .is_some(),
        "project_id with member-access expr must parse and populate KnowledgeDecl::project_id"
    );
}

#[tokio::test]
async fn agent_without_store_rejects_knowledge_query_like_recall() {
    let source = r#"
agent keeper
  on ping
    r = recall "fact"
    say r
  on ask
    r = knowledge.query(query: "fact", max_tokens: 10)
    say r
  on replace
    r = knowledge.supersede(id: "x", content: "y")
    say r
"#;
    let program = forge::parser::parse(source).expect("parse failed");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");
    let agent = forge::runtime::agent::AgentProcess::new(
        decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );

    let recall_err = agent
        .dispatch("ping", std::collections::HashMap::new())
        .await
        .expect_err("recall without a store must error");
    let query_err = agent
        .dispatch("ask", std::collections::HashMap::new())
        .await
        .expect_err("knowledge.query without a store must error");
    let supersede_err = agent
        .dispatch("replace", std::collections::HashMap::new())
        .await
        .expect_err("knowledge.supersede without a store must error");
    assert_eq!(recall_err.to_string(), query_err.to_string());
    assert_eq!(recall_err.to_string(), supersede_err.to_string());
    assert!(
        recall_err
            .to_string()
            .contains(
                "recall, knowledge.query, knowledge.list, knowledge.open and knowledge.supersede require an agent with a knowledge store"
            ),
        "unexpected error: {recall_err}"
    );
}

#[tokio::test]
async fn endpoint_knowledge_supersede_uses_standalone_store_and_requires_one() {
    let tmp = TempDir::new().unwrap();
    let store_arg = tmp.path().join("ks").to_string_lossy().replace('\\', "/");
    let source = "\
endpoint save(existing: Text, replacement: Text) -> Text
  give knowledge.supersede(id: existing, content: replacement)
";
    let program = forge::parser::parse(source).expect("parse failed");

    let mut store = KnowledgeStore::new(&store_arg, Some(100), None).unwrap();
    store
        .learn_direct("OLDONLY endpoint fact", None, Some(1.0))
        .unwrap();
    let old_id = store.export_entries()[0].id.clone();
    let args = std::collections::HashMap::from([
        (
            "existing".to_string(),
            ConfidentValue::deterministic(Value::Text(old_id.clone())),
        ),
        (
            "replacement".to_string(),
            ConfidentValue::deterministic(Value::Text("NEWONLY endpoint fact".to_string())),
        ),
    ]);

    let no_store =
        forge::runtime::executor::TaskExecutor::new(program.clone(), mock_registry(), None)
            .with_stdout_echo(false);
    let err = no_store
        .exec_endpoint("save", args.clone(), None)
        .await
        .expect_err("supersede without a store must error, not silently succeed");
    assert!(
        matches!(
            &err,
            forge::runtime::executor::RuntimeError::FlowError(message)
                if message.contains("knowledge.supersede")
                    && message.contains("knowledge store")
        ),
        "unexpected error: {err:?}"
    );

    let executor = forge::runtime::executor::TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_knowledge_store(store);
    let result = executor
        .exec_endpoint("save", args, None)
        .await
        .expect("supersede with a standalone store must succeed");
    let new_id = match &result.value.value {
        Value::Text(id) => id.clone(),
        other => panic!("expected Text id, got: {other:?}"),
    };
    assert_ne!(new_id, old_id);

    let mut reloaded = KnowledgeStore::new(&store_arg, Some(100), None).unwrap();
    assert_eq!(reloaded.entry_count(), 1);
    assert_eq!(
        reloaded.export_entries()[0].content,
        "NEWONLY endpoint fact"
    );
    assert!(matches!(
        reloaded.open(&old_id, 100),
        Err(forge::runtime::executor::RuntimeError::FlowError(message))
            if message.contains(&new_id)
    ));
}

fn mock_registry() -> std::sync::Arc<forge::llm::registry::ProviderRegistry> {
    let mock = forge::llm::providers::mock::MockProvider::new("mock").with_default("mock response");
    let mut registry = forge::llm::registry::ProviderRegistry::new("mock");
    registry.register("mock", std::sync::Arc::new(mock));
    std::sync::Arc::new(registry)
}

fn assert_storage_naming_path(err: forge::runtime::executor::RuntimeError, store_path: &str) {
    match err {
        forge::runtime::executor::RuntimeError::Storage { key, message } => {
            assert_eq!(key, store_path);
            assert!(
                message.contains(store_path) && message.contains("knowledge.json"),
                "error must name the store and file path '{store_path}', got: {message}"
            );
        }
        other => panic!("expected Storage error, got: {other:?}"),
    }
}

#[tokio::test]
async fn damaged_store_blocks_direct_dispatch_repeatably() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"
agent keeper
  knowledge store: "{store_arg}"
  on ping
    say "HANDLER-RAN"
    give "pong"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");

    let agent = forge::runtime::agent::AgentProcess::new(
        decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );

    let first = agent
        .dispatch("ping", std::collections::HashMap::new())
        .await
        .expect_err("first dispatch must fail on a damaged store");
    let second = agent
        .dispatch("ping", std::collections::HashMap::new())
        .await
        .expect_err("second dispatch must fail the same way");

    assert_storage_naming_path(first, &store_arg);
    assert_storage_naming_path(second, &store_arg);
    assert!(
        agent.outputs().is_empty(),
        "handler must not run: {:?}",
        agent.outputs()
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
}

#[tokio::test]
async fn damaged_store_blocks_pool_worker_handler() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"
agent Worker
  knowledge store: "{store_arg}"
  on work
    say "HANDLER-RAN"

pool workers
  workers: Worker * 2
  strategy: all

fn main
  result = workers.send("work", "x")
  say "pool done"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let executor = forge::runtime::executor::TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("pool worker with a damaged store must fail");

    assert_storage_naming_path(err, &store_arg);
    assert!(
        !executor
            .outputs()
            .iter()
            .any(|line| line.contains("HANDLER-RAN")),
        "pool handler must not run: {:?}",
        executor.outputs()
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
}

#[tokio::test]
async fn damaged_store_pool_fastest_with_fallback_returns_storage_error() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"
agent Worker
  knowledge store: "{store_arg}"
  on work
    say "HANDLER-RAN"

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool workers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = workers.send("work", "x")
  say "pool done"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let executor = forge::runtime::executor::TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("pool worker with a damaged store must fail");

    assert_storage_naming_path(err, &store_arg);
    assert!(
        !executor.outputs().iter().any(|line| {
            line.contains("HANDLER-RAN")
                || line.contains("fallback-ran")
                || line.contains("pool done")
        }),
        "neither handler nor fallback may run: {:?}",
        executor.outputs()
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
}

#[tokio::test]
async fn damaged_store_pool_fastest_without_fallback_returns_storage_error() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let source = format!(
        r#"
agent Worker
  knowledge store: "{store_arg}"
  on work
    say "HANDLER-RAN"

pool workers
  workers: Worker * 2
  strategy: fastest

fn main
  result = workers.send("work", "x")
  say "pool done"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let executor = forge::runtime::executor::TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("pool worker with a damaged store must fail");

    assert_storage_naming_path(err, &store_arg);
    assert!(
        !executor
            .outputs()
            .iter()
            .any(|line| line.contains("HANDLER-RAN") || line.contains("pool done")),
        "pool handler must not run: {:?}",
        executor.outputs()
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
}

#[tokio::test]
async fn damaged_memory_and_store_dispatch_reports_store_error() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");

    let storage = std::sync::Arc::new(
        forge::runtime::storage::ForgeStorage::open(&tmp.path().join("store.redb"))
            .expect("open storage"),
    );
    storage
        .store("agent:keeper:memory", "{ not memory json")
        .expect("seed corrupt memory");

    let source = format!(
        r#"
agent keeper
  memory persistent
    note: Text
  knowledge store: "{store_arg}"
  on ping
    say "HANDLER-RAN"
    give "pong"
"#
    );
    let program = forge::parser::parse(&source).expect("parse failed");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");

    let agent = forge::runtime::agent::AgentProcess::new(
        decl,
        None,
        mock_registry(),
        None,
        program,
        Some(storage),
        None,
        None,
    );

    for _ in 0..2 {
        let err = agent
            .dispatch("ping", std::collections::HashMap::new())
            .await
            .expect_err("direct dispatch must fail with the damaged store error");
        match err {
            forge::runtime::executor::RuntimeError::Storage { key, message } => {
                assert_eq!(key, store_arg);
                assert!(
                    message.contains(&store_arg) && message.contains("knowledge.json"),
                    "dispatch must report the store error, got: {message}"
                );
            }
            other => panic!("expected knowledge store Storage error, got: {other:?}"),
        }
    }
    assert!(
        agent.outputs().is_empty(),
        "handler must not run: {:?}",
        agent.outputs()
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
}
