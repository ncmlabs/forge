// Knowledge store identity integration tests (#716, #711).
//
// Every test runs a real FORGE program through the real `forge run` binary or
// the serving binary, and checks both the persisted JSON file and what the
// program recalls.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use forge::runtime::knowledge_store::KnowledgeStore;
use tempfile::TempDir;

fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn store_dir(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn store_json(dir: &Path, name: &str) -> PathBuf {
    store_dir(dir, name).join("knowledge.json")
}

fn seed_store(path: &Path, content: &str, category: Option<&str>) {
    seed_store_scoped(path, None, content, category);
}

fn seed_store_scoped(path: &Path, project_id: Option<&str>, content: &str, category: Option<&str>) {
    let mut store = KnowledgeStore::new_scoped(&shell_path(path), project_id, None, None).unwrap();
    match category {
        Some(category) => store.learn_direct_categorized(content, category).unwrap(),
        None => store.learn_direct(content).unwrap(),
    }
}

fn entries(path: &Path) -> Vec<serde_json::Value> {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read knowledge file {}: {e}", path.display()));
    serde_json::from_str::<Vec<serde_json::Value>>(&raw)
        .unwrap_or_else(|e| panic!("parse knowledge file {}: {e}", path.display()))
}

fn contents(path: &Path) -> Vec<String> {
    entries(path)
        .into_iter()
        .filter_map(|entry| entry["content"].as_str().map(str::to_string))
        .collect()
}

fn write_program(dir: &Path, name: &str, source: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    path
}

fn clean_env(cmd: &mut Command, dir: &Path) {
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
}

fn run_program(dir: &Path, name: &str, source: &str) -> Output {
    let program = write_program(dir, name, source);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("run").arg("--json").arg(&program);
    clean_env(&mut cmd, dir);
    cmd.output().expect("run forge binary")
}

fn parse_json(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"))
}

fn say_lines(doc: &serde_json::Value) -> Vec<String> {
    doc["data"]["output"]
        .as_array()
        .unwrap_or_else(|| panic!("no output array in {doc}"))
        .iter()
        .filter_map(|line| line.as_str().map(str::to_string))
        .collect()
}

fn run_ok(dir: &Path, name: &str, source: &str) -> (serde_json::Value, Vec<String>) {
    let output = run_program(dir, name, source);
    assert_eq!(
        output.status.code(),
        Some(0),
        "forge run failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "success", "unexpected envelope: {doc}");
    let lines = say_lines(&doc);
    (doc, lines)
}

fn recall_line<'a>(lines: &'a [String], prefix: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting with {prefix:?} in {lines:?}"))
}

// ── Two agents, one store ───────────────────────────────────────────────────

#[test]
fn two_agents_declaring_one_store_share_entries_and_recall_each_other() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&store_dir(dir.path(), "shared"));
    let source = r#"
event BetaReady
  n: Number

event AlphaReady
  n: Number

agent alpha
  knowledge store: "$STORE"
  subscribe BetaReady
  on start
    learn "ALPHA-MARKER shared concurrency fact"
  on BetaReady(n: Number)
    r = recall "ALPHA-MARKER BETA-MARKER shared fact"
    say "alpha-recall {r}"
    emit AlphaReady(n: 1)
    retire

agent beta
  knowledge store: "$STORE"
  subscribe AlphaReady
  on start
    learn "BETA-MARKER shared concurrency fact"
    emit BetaReady(n: 1)
  on AlphaReady(n: Number)
    r = recall "ALPHA-MARKER BETA-MARKER shared fact"
    say "beta-recall {r}"
    retire

system shared_store
  use
    a: alpha
    b: beta
"#
    .replace("$STORE", &store);

    let (_doc, lines) = run_ok(dir.path(), "two_agents.forge", &source);
    let disk = contents(&store_json(dir.path(), "shared"));
    assert_eq!(disk.len(), 2, "both entries must be persisted: {disk:?}");
    assert!(disk.iter().any(|entry| entry.contains("ALPHA-MARKER")));
    assert!(disk.iter().any(|entry| entry.contains("BETA-MARKER")));

    let alpha = recall_line(&lines, "alpha-recall ");
    assert!(
        alpha.contains("ALPHA-MARKER") && alpha.contains("BETA-MARKER"),
        "alpha must recall both entries: {alpha}"
    );
    let beta = recall_line(&lines, "beta-recall ");
    assert!(
        beta.contains("ALPHA-MARKER") && beta.contains("BETA-MARKER"),
        "beta must recall both entries: {beta}"
    );
}

// ── Several agents learning concurrently ────────────────────────────────────

#[test]
fn several_system_agents_learning_concurrently_lose_no_entry() {
    const N: usize = 8;
    let dir = TempDir::new().unwrap();
    let store = shell_path(&store_dir(dir.path(), "concurrent"));
    let mut source = String::from("event Ready\n  n: Number\n\n");
    for i in 0..N {
        source.push_str(&format!(
            "agent writer{i}\n  knowledge store: \"{store}\"\n  on start\n    learn \"CONCURRENT-{i} shared concurrency fact marker\"\n    emit Ready(n: 1)\n\n"
        ));
    }
    source.push_str(&format!(
        "agent reader\n  memory\n    count: Number\n  knowledge store: \"{store}\"\n  subscribe Ready\n  on Ready(n: Number)\n    memory.count = memory.count + 1\n    if memory.count == {N}\n      r = recall \"shared concurrency fact marker\"\n      say \"reader-recall {{r}}\"\n      retire\n\nsystem concurrent\n  use\n"
    ));
    for i in 0..N {
        source.push_str(&format!("    w{i}: writer{i}\n"));
    }
    source.push_str("    r: reader\n");

    let (_doc, lines) = run_ok(dir.path(), "concurrent.forge", &source);
    let disk = contents(&store_json(dir.path(), "concurrent"));
    assert_eq!(disk.len(), N, "all {N} entries must be persisted: {disk:?}");
    for i in 0..N {
        let marker = format!("CONCURRENT-{i}");
        assert!(
            disk.iter().any(|entry| entry.contains(&marker)),
            "missing {marker} in {disk:?}"
        );
    }

    let recall = recall_line(&lines, "reader-recall ");
    for i in 0..N {
        let marker = format!("CONCURRENT-{i}");
        assert!(
            recall.contains(&marker),
            "recall must return {marker}: {recall}"
        );
    }
}

// ── Child with its own store ────────────────────────────────────────────────

#[test]
fn child_declaring_its_own_store_writes_that_store_not_the_parents() {
    let dir = TempDir::new().unwrap();
    let parent_store = shell_path(&store_dir(dir.path(), "parent"));
    let child_store = shell_path(&store_dir(dir.path(), "child"));
    let source = r#"
agent child
  knowledge store: "$CHILD"
  on start
    learn "CHILD-MARKER child private fact"
    r = recall "CHILD-MARKER child private fact"
    say "child-recall {r}"

agent parent
  knowledge store: "$PARENT"
  on start
    learn "PARENT-MARKER parent fact"
    spawn child as "kid"

system child_store
  use
    p: parent
"#
    .replace("$PARENT", &parent_store)
    .replace("$CHILD", &child_store);

    let (_doc, lines) = run_ok(dir.path(), "child_store.forge", &source);
    let parent_disk = contents(&store_json(dir.path(), "parent"));
    assert!(
        parent_disk
            .iter()
            .any(|entry| entry.contains("PARENT-MARKER")),
        "parent entry missing: {parent_disk:?}"
    );
    assert!(
        !parent_disk
            .iter()
            .any(|entry| entry.contains("CHILD-MARKER")),
        "child wrote into the parent's store: {parent_disk:?}"
    );

    let child_json = store_json(dir.path(), "child");
    assert!(child_json.exists(), "child store file must exist");
    let child_disk = contents(&child_json);
    assert!(
        child_disk
            .iter()
            .any(|entry| entry.contains("CHILD-MARKER")),
        "child entry missing from its own store: {child_disk:?}"
    );
    assert!(
        !child_disk
            .iter()
            .any(|entry| entry.contains("PARENT-MARKER")),
        "child's own store received a parent entry: {child_disk:?}"
    );
    assert!(recall_line(&lines, "child-recall ").contains("CHILD-MARKER"));
}

// ── Child with the parent's store, no filter ────────────────────────────────

#[test]
fn child_with_parent_store_and_no_filter_shares_one_instance() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&store_dir(dir.path(), "shared"));
    let source = r#"
event ChildReady
  n: Number

agent child
  knowledge store: "$STORE"
  on start
    learn "CHILD-MARKER shared child fact"
    r = recall "PARENT-MARKER CHILD-MARKER shared fact"
    say "child-recall {r}"
    emit ChildReady(n: 1)

agent parent
  knowledge store: "$STORE"
  subscribe ChildReady
  on start
    learn "PARENT-MARKER shared parent fact"
    spawn child as "kid"
  on ChildReady(n: Number)
    r = recall "PARENT-MARKER CHILD-MARKER shared fact"
    say "parent-recall {r}"
    retire

system parent_child_shared
  use
    p: parent
"#
    .replace("$STORE", &store);

    let (_doc, lines) = run_ok(dir.path(), "shared_child.forge", &source);
    let disk = contents(&store_json(dir.path(), "shared"));
    assert_eq!(
        disk.len(),
        2,
        "both entries must be in the one file: {disk:?}"
    );
    assert!(disk.iter().any(|entry| entry.contains("PARENT-MARKER")));
    assert!(disk.iter().any(|entry| entry.contains("CHILD-MARKER")));

    for prefix in ["child-recall ", "parent-recall "] {
        let line = recall_line(&lines, prefix);
        assert!(
            line.contains("PARENT-MARKER") && line.contains("CHILD-MARKER"),
            "{prefix}must see both entries: {line}"
        );
    }
}

// ── Conflicting limits on one store ─────────────────────────────────────────

#[test]
fn two_agents_with_different_max_entries_on_one_store_fail_and_leave_file_unchanged() {
    let dir = TempDir::new().unwrap();
    let store_path = store_dir(dir.path(), "limited");
    seed_store(&store_path, "BASELINE-MARKER baseline fact", None);
    let json_path = store_json(dir.path(), "limited");
    let before = std::fs::read(&json_path).expect("read baseline store");

    let store = shell_path(&store_path);
    let source = r#"
agent a1
  knowledge store: "$STORE"
    max_entries: 10
  on start
    learn "A1-MARKER"
    say "a1-ran"

agent a2
  knowledge store: "$STORE"
    max_entries: 20
  on start
    learn "A2-MARKER"
    say "a2-ran"

system mismatch
  use
    one: a1
    two: a2
"#
    .replace("$STORE", &store);

    let output = run_program(dir.path(), "mismatch.forge", &source);
    assert_eq!(
        output.status.code(),
        Some(1),
        "conflicting limits must exit non-zero; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "error", "unexpected envelope: {doc}");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("different limits"),
        "expected a storage error naming the conflicting limits, got: {message}"
    );
    assert_eq!(
        std::fs::read(&json_path).expect("read store after failure"),
        before,
        "the refused open must leave the store file byte-identical"
    );
}

// ── Warden restart of one of two agents on one store ────────────────────────

#[test]
fn warden_restart_of_one_of_two_agents_on_one_store_keeps_both_entries_and_recalls_them() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&store_dir(dir.path(), "warden"));
    let source = r#"
event FirstReady
  n: Number

event SecondReady
  n: Number

event Work
  n: Number

event MarkerReady
  n: Number

event ReplacementReady
  n: Number

agent first
  knowledge store: "$STORE"
  subscribe Work
  subscribe MarkerReady
  on start
    learn "FIRST-MARKER first shared fact"
    emit FirstReady(n: 1)
  on Work(n: Number)
    requires n < 0 on fail: crash
    say "first-unreachable"
  on MarkerReady(n: Number)
    r = recall "FIRST-MARKER SECOND-MARKER SIBLING-MARKER shared fact"
    say "replacement-recall {r}"
    emit ReplacementReady(n: 1)
    retire

agent second
  knowledge store: "$STORE"
  subscribe WardenRestarted
  subscribe ReplacementReady
  on start
    learn "SECOND-MARKER second shared fact"
    emit SecondReady(n: 1)
  on WardenRestarted(agent_name: Text, cause: Text, retry_count: Number)
    learn "SIBLING-MARKER learned after restart"
    emit MarkerReady(n: 1)
  on ReplacementReady(n: Number)
    retire

agent coordinator
  memory
    ready: Number
  subscribe FirstReady
  subscribe SecondReady
  on start
    say "coordinator-started"
  on FirstReady(n: Number)
    memory.ready = memory.ready + 1
    if memory.ready == 2
      emit Work(n: 1)
      retire
  on SecondReady(n: Number)
    memory.ready = memory.ready + 1
    if memory.ready == 2
      emit Work(n: 1)
      retire

warden boss
  manages [first, second]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system warden_shared
  use
    f: first
    s: second
    c: coordinator
"#
    .replace("$STORE", &store);

    let (_doc, lines) = run_ok(dir.path(), "warden_restart.forge", &source);
    let disk = contents(&store_json(dir.path(), "warden"));
    assert_eq!(
        disk.len(),
        3,
        "every entry must survive the restart: {disk:?}"
    );
    assert!(disk.iter().any(|entry| entry.contains("FIRST-MARKER")));
    assert!(disk.iter().any(|entry| entry.contains("SECOND-MARKER")));
    assert!(disk.iter().any(|entry| entry.contains("SIBLING-MARKER")));

    let replacement = recall_line(&lines, "replacement-recall ");
    assert!(
        replacement.contains("FIRST-MARKER")
            && replacement.contains("SECOND-MARKER")
            && replacement.contains("SIBLING-MARKER"),
        "the replacement must recall all entries including the sibling's new marker: {replacement}"
    );
}

// ── Pool workers sharing a store ────────────────────────────────────────────

#[test]
fn pool_workers_sharing_a_store_lose_no_entry() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&store_dir(dir.path(), "pool"));
    let source = r#"
agent worker
  knowledge store: "$STORE"
  on work
    c = command ["sh", "-c", "echo $$"]
    if c.success
      learn "POOL-MARKER pid {c.stdout} shared pool fact"
      r = recall "POOL-MARKER pid {c.stdout} shared pool fact"
      say "pool-recall pid={c.stdout} {r}"
    give "ok"

pool workers
  workers: worker * 3
  strategy: all

fn main
  result = workers.send("work", "go")
  say "pool-done {result}"
"#
    .replace("$STORE", &store);

    let (_doc, lines) = run_ok(dir.path(), "pool_store.forge", &source);
    let disk = contents(&store_json(dir.path(), "pool"));
    assert_eq!(
        disk.len(),
        3,
        "all pool entries must be persisted: {disk:?}"
    );
    assert!(disk.iter().all(|entry| entry.contains("POOL-MARKER")));
    let recalls: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("pool-recall "))
        .collect();
    assert_eq!(
        recalls.len(),
        3,
        "every worker must recall its entry: {lines:?}"
    );
    let mut seen_pids = Vec::new();
    for line in &recalls {
        let pid = line
            .split_whitespace()
            .nth(1)
            .and_then(|token| token.strip_prefix("pid="))
            .unwrap_or_else(|| panic!("no worker pid in pool recall line: {line}"));
        let own_entry = format!("POOL-MARKER pid {pid} shared pool fact");
        assert!(
            line.contains(&own_entry),
            "worker {pid} must recall its own entry {own_entry:?}: {line}"
        );
        assert!(
            disk.iter().any(|entry| entry == &own_entry),
            "worker {pid}'s own entry {own_entry:?} must be persisted: {disk:?}"
        );
        seen_pids.push(pid.to_string());
    }
    seen_pids.sort();
    seen_pids.dedup();
    assert_eq!(seen_pids.len(), 3, "three distinct workers: {seen_pids:?}");
}

// ── Filtered spawn to a different store ─────────────────────────────────────

#[test]
fn filtered_spawn_to_a_different_store_transfers_and_leaves_parent_file_unchanged() {
    let dir = TempDir::new().unwrap();
    let parent_store = store_dir(dir.path(), "parent");
    seed_store(
        &parent_store,
        "PARENT-TRANSFER categorized fact",
        Some("TASKS"),
    );
    let parent_json = store_json(dir.path(), "parent");
    let before = std::fs::read(&parent_json).expect("read parent baseline");

    let child_store = shell_path(&store_dir(dir.path(), "child"));
    let parent_store_shell = shell_path(&parent_store);
    let source = r#"
agent child
  knowledge store: "$CHILD"
  on start
    learn "CHILD-OWN private fact"
    r = recall "PARENT-TRANSFER categorized fact"
    say "child-recall {r}"

agent parent
  knowledge store: "$PARENT"
  on start
    spawn child as "kid"
      with knowledge where category == "TASKS"

system transfer
  use
    p: parent
"#
    .replace("$PARENT", &parent_store_shell)
    .replace("$CHILD", &child_store);

    let (_doc, lines) = run_ok(dir.path(), "transfer.forge", &source);
    assert_eq!(
        std::fs::read(&parent_json).expect("read parent after run"),
        before,
        "the parent's store file must be unchanged by the filtered transfer"
    );

    let child_json = store_json(dir.path(), "child");
    assert!(child_json.exists(), "child store file must exist");
    let child_disk = entries(&child_json);
    assert_eq!(
        child_disk.len(),
        2,
        "child must hold the transferred and its own entry: {child_disk:?}"
    );
    assert!(child_disk.iter().any(
        |entry| entry["content"] == "PARENT-TRANSFER categorized fact"
            && entry["category"] == "TASKS"
    ));
    assert!(child_disk
        .iter()
        .any(|entry| entry["content"] == "CHILD-OWN private fact"));

    let recall = recall_line(&lines, "child-recall ");
    assert!(
        recall.contains("PARENT-TRANSFER categorized fact"),
        "child must recall the transferred entry: {recall}"
    );
}

fn assert_filtered_spawn_transfers_with_child_scope(
    parent_project: Option<&str>,
    child_project: Option<&str>,
) {
    let dir = TempDir::new().unwrap();
    let parent_store = store_dir(dir.path(), "parent");
    let child_store = store_dir(dir.path(), "child");
    let content = "TRANSFER-SCOPE categorized fact";
    seed_store_scoped(&parent_store, parent_project, content, Some("TASKS"));

    let parent_json = parent_project
        .map(|id| parent_store.join(id).join("knowledge.json"))
        .unwrap_or_else(|| parent_store.join("knowledge.json"));
    let before = std::fs::read(&parent_json).expect("read parent baseline");

    let scope_line = |id: Option<&str>| {
        id.map(|id| format!("    project_id: \"{id}\"\n"))
            .unwrap_or_default()
    };
    let source = r#"
agent child
  knowledge store: "$CHILD"
$CHILD_SCOPE  on start
    r = recall "TRANSFER-SCOPE categorized fact"
    say "child-recall {r}"

agent parent
  knowledge store: "$PARENT"
$PARENT_SCOPE  on start
    spawn child as "kid"
      with knowledge where category == "TASKS"

system transfer
  use
    p: parent
"#
    .replace("$PARENT_SCOPE", &scope_line(parent_project))
    .replace("$CHILD_SCOPE", &scope_line(child_project))
    .replace("$PARENT", &shell_path(&parent_store))
    .replace("$CHILD", &shell_path(&child_store));

    let (_doc, lines) = run_ok(dir.path(), "scope-transfer.forge", &source);
    assert_eq!(
        std::fs::read(&parent_json).expect("read parent after run"),
        before,
        "the parent's store file must be unchanged by the filtered transfer"
    );

    let child_json = child_project
        .map(|id| child_store.join(id).join("knowledge.json"))
        .unwrap_or_else(|| child_store.join("knowledge.json"));
    let child_disk = entries(&child_json);
    assert_eq!(
        child_disk.len(),
        1,
        "child must hold only the transferred entry: {child_disk:?}"
    );
    assert_eq!(child_disk[0]["content"], content);
    match child_project {
        Some(id) => assert_eq!(
            child_disk[0]["project_id"], id,
            "child's file must tag the transferred entry with its scope"
        ),
        None => assert!(
            child_disk[0]["project_id"].is_null(),
            "unscoped child's file must hold an unscoped entry: {:?}",
            child_disk[0]
        ),
    }

    let recall = recall_line(&lines, "child-recall ");
    assert!(
        recall.contains(content),
        "child must recall the transferred entry: {recall}"
    );
}

#[test]
fn filtered_spawn_unscoped_parent_unscoped_child_transfers_without_scope() {
    assert_filtered_spawn_transfers_with_child_scope(None, None);
}

#[test]
fn filtered_spawn_unscoped_parent_scoped_child_tags_entries_with_child_scope() {
    assert_filtered_spawn_transfers_with_child_scope(None, Some("child-scope"));
}

#[test]
fn filtered_spawn_scoped_parent_unscoped_child_clears_parent_scope() {
    assert_filtered_spawn_transfers_with_child_scope(Some("parent-scope"), None);
}

#[test]
fn filtered_spawn_scoped_parent_scoped_child_reassigns_entries_to_child_scope() {
    assert_filtered_spawn_transfers_with_child_scope(Some("parent-scope"), Some("child-scope"));
}

// ── Filtered spawn to the same store is refused ─────────────────────────────

const REFUSED_SAME_STORE_TEMPLATE: &str = r#"
agent child
  knowledge store: "$STORE"
  on start
    say "CHILD-ON-START"

agent parent
  knowledge store: "$STORE"
  on start
    spawn child as "kid"
$OPTIONS

system refused
  use
    p: parent
"#;

fn assert_same_store_spawn_refused(
    dir: &Path,
    name: &str,
    options: &str,
    store_path: &Path,
    before: &[u8],
) {
    let store = shell_path(store_path);
    let source = REFUSED_SAME_STORE_TEMPLATE
        .replace("$STORE", &store)
        .replace("$OPTIONS", options);
    let output = run_program(dir, name, &source);
    assert_eq!(
        output.status.code(),
        Some(1),
        "same-store filtered spawn must fail; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "error", "unexpected envelope: {doc}");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("child"),
        "message must name the child: {message}"
    );
    assert!(
        message.contains(&store),
        "message must name the store {store}: {message}"
    );
    assert!(
        message.contains("with knowledge where")
            && message.contains("own store")
            && message.contains("already sees every entry"),
        "message must say how to proceed: {message}"
    );
    let lines = say_lines(&doc);
    assert!(
        !lines.iter().any(|line| line.contains("CHILD-ON-START")),
        "the refused child must not run `on start`: {lines:?}"
    );
    assert_eq!(
        std::fs::read(store_json(dir, "same")).expect("read store after refusal"),
        before,
        "the parent's store file must be byte-identical after refusal"
    );
}

#[test]
fn filtered_spawn_to_same_store_is_refused_without_changing_parent_file() {
    let dir = TempDir::new().unwrap();
    let store_path = store_dir(dir.path(), "same");
    seed_store(&store_path, "SAME-BASELINE categorized fact", Some("TASKS"));
    let before = std::fs::read(store_json(dir.path(), "same")).unwrap();

    assert_same_store_spawn_refused(
        dir.path(),
        "same_store.forge",
        "      with knowledge where category == \"TASKS\"",
        &store_path,
        &before,
    );
}

#[test]
fn refused_spawn_does_not_evaluate_alias_with_side_effects() {
    let dir = TempDir::new().unwrap();
    let store_path = store_dir(dir.path(), "same");
    seed_store(&store_path, "SAME-BASELINE categorized fact", Some("TASKS"));
    let json_path = store_json(dir.path(), "same");
    let before = std::fs::read(&json_path).expect("read baseline store");

    let store = shell_path(&store_path);
    let source = r#"
agent child
  knowledge store: "$STORE"
  on start
    say "CHILD-ON-START"

task learn_alias
  gives Text
  do
    learn "ALIAS-SIDE-EFFECT"
    give "kid"

agent parent
  knowledge store: "$STORE"
  on start
    spawn child as "{learn_alias()}"
      with knowledge where category == "TASKS"

system refused_alias
  use
    p: parent
"#
    .replace("$STORE", &store);

    let output = run_program(dir.path(), "same_store_alias.forge", &source);
    assert_eq!(
        output.status.code(),
        Some(1),
        "same-store filtered spawn must fail; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "error", "unexpected envelope: {doc}");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("with knowledge where"),
        "expected the same-store refusal, got: {message}"
    );
    let lines = say_lines(&doc);
    assert!(
        !lines.iter().any(|line| line.contains("CHILD-ON-START")),
        "the refused child must not run `on start`: {lines:?}"
    );
    assert_eq!(
        std::fs::read(&json_path).expect("read store after refusal"),
        before,
        "the refused spawn must not evaluate the alias (which learns a marker)"
    );
}

#[test]
fn filtered_spawn_to_same_store_with_isolate_leaves_no_worktree_or_branch() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path();
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "forge-test@example.invalid"]);
    run_git(&["config", "user.name", "forge test"]);
    std::fs::write(repo.join("seed.txt"), "seed\n").unwrap();
    run_git(&["add", "seed.txt"]);
    run_git(&["commit", "-q", "-m", "seed"]);

    let branch = "feature/720-refused-spawn";
    let worktree = repo.join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");

    let store_path = store_dir(repo, "same");
    seed_store(&store_path, "SAME-BASELINE categorized fact", Some("TASKS"));
    let before = std::fs::read(store_json(repo, "same")).unwrap();

    assert_same_store_spawn_refused(
        repo,
        "same_store_isolate.forge",
        &format!(
            "      isolate worktree \"{branch}\"\n      with knowledge where category == \"TASKS\""
        ),
        &store_path,
        &before,
    );

    assert!(
        !worktree.exists(),
        "a refused spawn left its worktree behind: {}",
        worktree.display()
    );
    let branch_list = Command::new("git")
        .current_dir(repo)
        .args(["branch", "--list", branch])
        .output()
        .expect("list branches");
    assert!(
        String::from_utf8_lossy(&branch_list.stdout)
            .trim()
            .is_empty(),
        "a refused spawn created branch {branch}"
    );
    let worktrees = Command::new("git")
        .current_dir(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("list worktrees");
    assert!(
        !String::from_utf8_lossy(&worktrees.stdout).contains(branch),
        "a refused spawn registered a worktree for {branch}"
    );
}

// ── forge serve: endpoint recall sees later agent learning ─────────────────

/// Wait until the server answers an HTTP request, not merely accepts a TCP
/// connection: a connection can succeed against another test's server that
/// inherited the `free_port` probe, or against the backlog before the accept
/// loop runs. Any HTTP response (including the fallback 404 for this probe
/// path) proves the server is answering. A child that exits early is
/// reported with its stderr instead of being waited on.
async fn wait_for_http_answer(child: &mut tokio::process::Child, port: u16, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = tokio::io::AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!(
                    "forge serve exited before answering an HTTP request on port {port}: {status}; stderr: {stderr}"
                );
            }
            if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for forge serve to answer an HTTP request");
}

#[tokio::test]
async fn serve_endpoint_recall_sees_entry_an_agent_learns_after_startup() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command as AsyncCommand;

    let dir = TempDir::new().unwrap();
    let store_path = store_dir(dir.path(), "serve");
    let store = shell_path(&store_path);
    let source = r#"#! boundary: server

event Learn
  n: Number

agent learner
  knowledge store: "$STORE"
  subscribe Learn
  on Learn(n: Number)
    learn "REALTIME-MARKER learned after startup"
    say "learner-updated"

agent spawned_child
  knowledge store: "$STORE"
  on start
    learn "SPAWNED-CHILD-MARKER endpoint filtered spawn fact"
    say "spawned-child-started"

endpoint teach() -> Text
  emit Learn(n: 1)
  give "teaching"

endpoint spawn_filtered() -> Text
  child = spawn spawned_child as "kid"
      with knowledge where category == "TASKS"
  give "spawned"

task lookup_answer
  gives Text
  do
    prior = recall "REALTIME-MARKER learned after startup"
    when prior.sure -> give prior
    when prior.unsure -> give "partial: {prior}"
    else -> give "no memory"

endpoint lookup() -> Text
  give lookup_answer()

system live
  use
    l: learner
"#
    .replace("$STORE", &store);
    let program = write_program(dir.path(), "serve.forge", &source);

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        listener.local_addr().unwrap().port()
    };

    let mut cmd = AsyncCommand::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("serve")
        .arg(&program)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    let mut child = cmd.spawn().expect("spawn forge serve");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    let listening = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read server stdout")
                .unwrap_or_default();
            if line.starts_with("Listening on") {
                break true;
            }
            if line.is_empty() {
                break false;
            }
        }
    })
    .await
    .unwrap_or(false);
    if !listening {
        drop(lines);
        let _ = child.kill().await;
        let _ = child.wait().await;
        let stderr = child.stderr.take();
        let err = match stderr {
            Some(stderr) => {
                let mut buf = String::new();
                let mut reader = BufReader::new(stderr);
                use tokio::io::AsyncReadExt;
                let _ = reader.read_to_string(&mut buf).await;
                buf
            }
            None => String::new(),
        };
        panic!("forge serve exited before listening; stderr: {err}");
    }

    wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let json_path = store_json(dir.path(), "serve");

    // Retry teaching until the system runtime's agent has subscribed and
    // persisted the entry (the system starts in a background task).
    let mut learned = false;
    for _ in 0..50 {
        let _ = client
            .get(format!("{base}/teach"))
            .send()
            .await
            .expect("teach request");
        tokio::time::sleep(Duration::from_millis(100)).await;
        if json_path.exists()
            && contents(&json_path)
                .iter()
                .any(|entry| entry.contains("REALTIME-MARKER"))
        {
            learned = true;
            break;
        }
    }
    assert!(learned, "agent never persisted the learned entry");

    let response = client
        .get(format!("{base}/lookup"))
        .send()
        .await
        .expect("lookup request");
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("REALTIME-MARKER learned after startup"),
        "endpoint recall is stale; body: {body}"
    );

    // A spawn from an endpoint has no spawning agent store, so a filtered
    // spawn onto the endpoint's own store is allowed and transfers nothing.
    let spawn_response = client
        .get(format!("{base}/spawn_filtered"))
        .send()
        .await
        .expect("spawn_filtered request");
    assert_eq!(
        spawn_response.status(),
        200,
        "endpoint filtered spawn must not be refused"
    );
    assert_eq!(spawn_response.text().await.unwrap(), "spawned");
    assert!(
        contents(&json_path)
            .iter()
            .any(|entry| entry.contains("SPAWNED-CHILD-MARKER")),
        "the endpoint-spawned child must run and learn into the shared store"
    );
}
