// Real `forge run` / `forge check` tests for `knowledge.query(query:, max_tokens:)`
// (#604). These exercise the same retrieval path as `recall`, the caller-chosen
// bound, scoping, and argument errors through the CLI binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forge::runtime::knowledge_store::KnowledgeStore;
use tempfile::TempDir;

fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn seed_store(path: &Path, project_id: Option<&str>, contents: &[&str]) {
    let mut store =
        KnowledgeStore::new_scoped(&shell_path(path), project_id, Some(100), None).unwrap();
    for content in contents {
        store.learn_direct(content, None, Some(1.0)).unwrap();
    }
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

fn check_program(dir: &Path, name: &str, source: &str) -> Output {
    let program = write_program(dir, name, source);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("check").arg("--json").arg(&program);
    clean_env(&mut cmd, dir);
    cmd.output().expect("check forge binary")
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

fn run_ok(dir: &Path, name: &str, source: &str) -> Vec<String> {
    let output = run_program(dir, name, source);
    assert_eq!(
        output.status.code(),
        Some(0),
        "forge run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "success", "unexpected envelope: {doc}");
    say_lines(&doc)
}

fn line_starting<'a>(lines: &'a [String], prefix: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting with {prefix:?} in {lines:?}"))
}

fn agent_source(store: &str, scope: Option<&str>, handler: &str) -> String {
    let scope_line = scope
        .map(|s| format!("    project_id: \"{s}\"\n"))
        .unwrap_or_default();
    format!(
        "agent keeper\n  knowledge store: \"{store}\"\n{scope_line}  on start\n{handler}    retire\n\nfn main\n  spawn keeper as \"k\"\n"
    )
}

// ── Bound behavior ──────────────────────────────────────────────────────────

#[test]
fn oversized_first_hit_is_skipped_and_the_exact_bound_is_respected() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    let oversized = format!("sample {}ENDMARK", "abcdefgh ".repeat(1000));
    // 9,014 UTF-8 bytes = ceil(9014 / 4) = 2,254 estimated tokens.
    assert_eq!(oversized.len().div_ceil(4), 2254);
    seed_store(Path::new(&store), None, &[&oversized]);

    let handler_over = "    r = knowledge.query(query: \"sample\", max_tokens: 2000)\n    when r.sure -> say \"SURE:{r}\"\n    else -> say \"EMPTY:{r}\"\n";
    let lines = run_ok(
        dir.path(),
        "over.forge",
        &agent_source(&store, None, handler_over),
    );
    assert_eq!(line_starting(&lines, "EMPTY:"), "EMPTY:");
    assert!(
        lines.iter().all(|line| !line.contains("ENDMARK")),
        "oversized first hit must not be clipped or returned: {lines:?}"
    );

    // One token over the exact estimate still skips; the exact estimate
    // returns the whole entry.
    for (budget, expect_content) in [(2253, false), (2254, true)] {
        let handler = format!(
            "    r = knowledge.query(query: \"sample\", max_tokens: {budget})\n    when r.sure -> say \"SURE:{{r}}\"\n    else -> say \"EMPTY:{{r}}\"\n"
        );
        let lines = run_ok(
            dir.path(),
            &format!("exact-{budget}.forge"),
            &agent_source(&store, None, &handler),
        );
        if expect_content {
            assert_eq!(
                line_starting(&lines, "SURE:"),
                format!("SURE:{oversized}"),
                "whole entry must be returned at exact bound"
            );
        } else {
            assert_eq!(line_starting(&lines, "EMPTY:"), "EMPTY:");
        }
    }
}

#[test]
fn second_hit_crossing_the_bound_is_skipped_and_a_smaller_later_hit_fits() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    // Scores tie on tf("alpha") == 1, so insertion order is returned order:
    // A = 3 tokens, B = 32 tokens, C = 3 tokens; separator = 2 tokens.
    // Budget 8 = 3 + 2 + 3, so A and C fit, B would cross.
    let big = format!("alpha {}", "zebra ".repeat(20));
    seed_store(
        Path::new(&store),
        None,
        &["alpha beta", &big, "alpha gamma"],
    );

    let handler = "    r = knowledge.query(query: \"alpha\", max_tokens: 8)\n    when r.sure -> say \"OUT:{r}\"\n    else -> say \"EMPTY:{r}\"\n";
    let lines = run_ok(
        dir.path(),
        "second.forge",
        &agent_source(&store, None, handler),
    );
    let out = line_starting(&lines, "OUT:");
    assert_eq!(out, "OUT:alpha beta\n---\nalpha gamma", "lines: {lines:?}");
    assert!(!out.contains("zebra"), "crossing hit leaked: {out}");
}

#[test]
fn max_tokens_zero_returns_empty_text_with_zero_confidence() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    seed_store(Path::new(&store), None, &["alpha beta"]);

    let handler = "    r = knowledge.query(query: \"alpha\", max_tokens: 0)\n    when r.unreliable -> say \"ZERO:{r}\"\n    else -> say \"OTHER:{r}\"\n";
    let lines = run_ok(
        dir.path(),
        "zero.forge",
        &agent_source(&store, None, handler),
    );
    assert_eq!(line_starting(&lines, "ZERO:"), "ZERO:");
    assert!(
        lines.iter().all(|line| !line.contains("alpha")),
        "max_tokens 0 must not return an entry: {lines:?}"
    );
}

// ── Shared retrieval path and scope filter ─────────────────────────────────

#[test]
fn recall_and_knowledge_query_at_2000_return_the_same_text() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    seed_store(
        Path::new(&store),
        None,
        &["contract retry budget fact", "contract release gate fact"],
    );

    let handler = "    a = recall \"contract\"\n    b = knowledge.query(query: \"contract\", max_tokens: 2000)\n    say \"RECALL:{a}\"\n    say \"QUERY:{b}\"\n";
    let lines = run_ok(
        dir.path(),
        "same.forge",
        &agent_source(&store, None, handler),
    );
    let recall = line_starting(&lines, "RECALL:");
    let query = line_starting(&lines, "QUERY:");
    assert_eq!(
        recall.strip_prefix("RECALL:"),
        query.strip_prefix("QUERY:"),
        "both spellings must use one retrieval path"
    );
    assert!(
        recall.contains("contract retry budget fact"),
        "expected a non-empty recall: {recall:?}"
    );
}

#[test]
fn scoped_stores_filter_foreign_scope_markers_for_both_spellings() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    let root = Path::new(&store);
    seed_store(root, Some("pkg-a"), &["ZX-A-604 scoped marker fact"]);
    seed_store(root, Some("pkg-b"), &["ZX-B-604 foreign marker fact"]);

    let handler = "    a = recall \"marker\"\n    b = knowledge.query(query: \"marker\", max_tokens: 2000)\n    say \"RECALL:{a}\"\n    say \"QUERY:{b}\"\n";

    let lines_a = run_ok(
        dir.path(),
        "scope-a.forge",
        &agent_source(&store, Some("pkg-a"), handler),
    );
    for prefix in ["RECALL:", "QUERY:"] {
        let line = line_starting(&lines_a, prefix);
        assert!(
            line.contains("ZX-A-604"),
            "pkg-a must see its entry: {line}"
        );
        assert!(
            !line.contains("ZX-B-604"),
            "pkg-a must never see pkg-b's entry: {line}"
        );
    }

    let lines_b = run_ok(
        dir.path(),
        "scope-b.forge",
        &agent_source(&store, Some("pkg-b"), handler),
    );
    for prefix in ["RECALL:", "QUERY:"] {
        let line = line_starting(&lines_b, prefix);
        assert!(
            line.contains("ZX-B-604"),
            "pkg-b must see its entry: {line}"
        );
        assert!(
            !line.contains("ZX-A-604"),
            "pkg-b must never see pkg-a's entry: {line}"
        );
    }
}

#[test]
fn no_store_in_main_returns_empty_for_both_spellings() {
    let dir = TempDir::new().unwrap();
    let source = "\
fn main
  a = recall \"contract\"
  b = knowledge.query(query: \"contract\", max_tokens: 10)
  say \"RECALL:{a}\"
  say \"QUERY:{b}\"
";
    let lines = run_ok(dir.path(), "no-store.forge", source);
    assert_eq!(line_starting(&lines, "RECALL:"), "RECALL:");
    assert_eq!(line_starting(&lines, "QUERY:"), "QUERY:");
}

#[test]
fn knowledge_query_evaluates_arguments_in_source_order() {
    let dir = TempDir::new().unwrap();
    let tasks = "\
task query_arg
  gives Text
  do
    say \"arg-query\"
    give \"q\"

task tokens_arg
  gives Number
  do
    say \"arg-max\"
    give 10

";
    let cases = [
        (
            "query-first.forge",
            "  r = knowledge.query(query: query_arg(), max_tokens: tokens_arg())\n",
            ["arg-query", "arg-max"],
        ),
        (
            "max-first.forge",
            "  r = knowledge.query(max_tokens: tokens_arg(), query: query_arg())\n",
            ["arg-max", "arg-query"],
        ),
    ];
    for (name, call, expected) in cases {
        let source = format!("{tasks}fn main\n{call}  say r\n");
        let lines = run_ok(dir.path(), name, &source);
        assert_eq!(
            lines.iter().take(2).map(String::as_str).collect::<Vec<_>>(),
            expected,
            "{name}: arguments must evaluate in source order: {lines:?}"
        );
    }
}

// ── Identifier compatibility ────────────────────────────────────────────────

#[test]
fn knowledge_named_variable_parameter_and_field_keeps_working() {
    let dir = TempDir::new().unwrap();
    let source = "\
type Note
  knowledge: Text

task echo
  needs knowledge: Text
  gives Text
  do
    note = Note(knowledge: knowledge)
    give note.knowledge

fn main
  knowledge = \"fact\"
  say echo(knowledge)
";
    let lines = run_ok(dir.path(), "knowledge-ident.forge", source);
    assert_eq!(lines, vec!["fact".to_string()]);
}

// ── Argument validation ─────────────────────────────────────────────────────

#[test]
fn check_reports_knowledge_query_argument_errors_naming_the_argument() {
    let dir = TempDir::new().unwrap();
    let cases = [
        (
            "missing max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\")\n  give r\n",
            "max_tokens",
        ),
        (
            "missing query",
            "fn main\n  r = knowledge.query(max_tokens: 10)\n  give r\n",
            "query",
        ),
        (
            "unknown argument",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 10, foo: 1)\n  give r\n",
            "foo",
        ),
        (
            "duplicate query",
            "fn main\n  r = knowledge.query(query: \"q\", query: \"p\", max_tokens: 10)\n  give r\n",
            "query",
        ),
        (
            "non-Text query",
            "fn main\n  r = knowledge.query(query: 1, max_tokens: 10)\n  give r\n",
            "query",
        ),
        (
            "negative max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: -1)\n  give r\n",
            "max_tokens",
        ),
        (
            "fractional max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 1.5)\n  give r\n",
            "max_tokens",
        ),
        (
            "non-number max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: \"10\")\n  give r\n",
            "max_tokens",
        ),
        (
            "infinite max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 1 / 0)\n  give r\n",
            "max_tokens",
        ),
        (
            "NaN max_tokens",
            "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 0 / 0)\n  give r\n",
            "max_tokens",
        ),
    ];

    for (name, source, needle) in cases {
        let output = check_program(
            dir.path(),
            &format!("check-{}.forge", name.replace(' ', "-")),
            source,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: expected forge check failure; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = parse_json(&output);
        assert_eq!(doc["status"], "error", "{name}: {doc}");
        let diags = doc["data"]["diagnostics"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: no diagnostics: {doc}"));
        let messages = diags
            .iter()
            .filter_map(|d| d["message"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            messages.contains(needle),
            "{name}: diagnostics must name `{needle}`: {messages}"
        );
        assert!(
            diags.iter().any(|d| d["code"] == "E014"),
            "{name}: expected E014: {diags:?}"
        );
    }
}

#[test]
fn runtime_reports_dynamic_knowledge_query_argument_errors_naming_the_argument() {
    let dir = TempDir::new().unwrap();
    let cases = [
        (
            "non-Text query",
            "fn main\n  q = 42\n  r = knowledge.query(query: q, max_tokens: 10)\n  say r\n",
            "query",
        ),
        (
            "negative max_tokens",
            "fn main\n  n = -1\n  r = knowledge.query(query: \"q\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
        (
            "fractional max_tokens",
            "fn main\n  n = 1.5\n  r = knowledge.query(query: \"q\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
        (
            "non-number max_tokens",
            "fn main\n  n = \"ten\"\n  r = knowledge.query(query: \"q\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
    ];

    for (name, source, needle) in cases {
        let output = run_program(
            dir.path(),
            &format!("runtime-{}.forge", name.replace(' ', "-")),
            source,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: expected runtime failure; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = parse_json(&output);
        assert_eq!(doc["status"], "error", "{name}: {doc}");
        let message = doc["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(needle),
            "{name}: runtime error must name `{needle}`: {message}"
        );
    }
}

// ── knowledge.list and knowledge.open (#604) ───────────────────────────────

#[test]
fn knowledge_list_and_open_work_in_a_loop_with_try_or_and_uncertainty() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    seed_store(Path::new(&store), None, &["alpha beta", "alpha gamma"]);

    let handler = r#"    found = knowledge.list(query: "alpha", limit: 5)
    say "COUNT:{found.length}"
    for ref in found
      say "REF:{ref.source}"
      entry = knowledge.open(id: ref.id, max_tokens: 100)
      when entry.sure -> say "OPEN:{entry}"
      else -> say "LOW:{entry}"
      small = try knowledge.open(id: ref.id, max_tokens: 1) or "TOO_SMALL"
      say "SMALL:{small}"
    missing = try knowledge.open(id: "no-such-id", max_tokens: 100) or "UNKNOWN"
    say "MISSING:{missing}"
    empty = knowledge.list(query: "alpha", limit: 0)
    say "ZERO:{empty.length}:{empty}"
"#;
    let output = run_program(
        dir.path(),
        "list-open.forge",
        &agent_source(&store, None, handler),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "forge run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "success", "unexpected envelope: {doc}");
    let lines = say_lines(&doc);
    assert_eq!(
        lines,
        vec![
            "COUNT:2",
            "REF:direct",
            "OPEN:alpha beta",
            "SMALL:TOO_SMALL",
            "REF:direct",
            "OPEN:alpha gamma",
            "SMALL:TOO_SMALL",
            "MISSING:UNKNOWN",
            "ZERO:0:[]",
        ]
    );
    let summary = &doc["data"]["summary"];
    assert_eq!(summary["cost_usd"], 0.0);
    assert_eq!(summary["llm_calls"], 0);
    assert_eq!(summary["tokens_in"], 0);
    assert_eq!(summary["tokens_out"], 0);
}

#[test]
fn knowledge_list_records_use_match_confidence_in_loops_and_index() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    seed_store(Path::new(&store), None, &["alpha beta", "alpha gamma"]);

    let handler = r#"    found = knowledge.list(query: "alpha zebra", limit: 5)
    when found.sure -> say "LIST_SURE"
    else -> say "LIST_ELSE"
    for ref in found
      when ref.sure -> say "LOOP_SURE:{ref.id}"
      else -> say "LOOP_ELSE:{ref.confidence}"
    first = found[0]
    when first.sure -> say "FIRST_SURE"
    else -> say "FIRST_ELSE"
"#;
    let lines = run_ok(
        dir.path(),
        "list-confidence.forge",
        &agent_source(&store, None, handler),
    );
    assert_eq!(
        lines,
        vec!["LIST_ELSE", "LOOP_ELSE:1", "LOOP_ELSE:1", "FIRST_ELSE"]
    );
}

#[test]
fn runtime_reports_dynamic_knowledge_list_and_open_argument_errors() {
    let dir = TempDir::new().unwrap();
    let cases = [
        (
            "list non-Text query",
            "fn main\n  q = 1\n  r = knowledge.list(query: q, limit: 5)\n  say r\n",
            "query",
        ),
        (
            "list negative limit",
            "fn main\n  n = -1\n  r = knowledge.list(query: \"q\", limit: n)\n  say r\n",
            "limit",
        ),
        (
            "list fractional limit",
            "fn main\n  n = 1.5\n  r = knowledge.list(query: \"q\", limit: n)\n  say r\n",
            "limit",
        ),
        (
            "list non-number limit",
            "fn main\n  n = \"ten\"\n  r = knowledge.list(query: \"q\", limit: n)\n  say r\n",
            "limit",
        ),
        (
            "open non-Text id",
            "fn main\n  i = 42\n  r = knowledge.open(id: i, max_tokens: 10)\n  say r\n",
            "id",
        ),
        (
            "open negative max_tokens",
            "fn main\n  n = -1\n  r = knowledge.open(id: \"x\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
        (
            "open fractional max_tokens",
            "fn main\n  n = 1.5\n  r = knowledge.open(id: \"x\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
        (
            "open non-number max_tokens",
            "fn main\n  n = \"ten\"\n  r = knowledge.open(id: \"x\", max_tokens: n)\n  say r\n",
            "max_tokens",
        ),
        (
            "supersede non-Text id",
            "fn main\n  i = 42\n  r = knowledge.supersede(id: i, content: \"c\")\n  say r\n",
            "id",
        ),
        (
            "supersede non-Text content",
            "fn main\n  c = 42\n  r = knowledge.supersede(id: \"x\", content: c)\n  say r\n",
            "content",
        ),
    ];

    for (name, source, needle) in cases {
        let output = run_program(
            dir.path(),
            &format!("runtime-{}.forge", name.replace(' ', "-")),
            source,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: expected runtime failure; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = parse_json(&output);
        assert_eq!(doc["status"], "error", "{name}: {doc}");
        let message = doc["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(needle),
            "{name}: runtime error must name `{needle}`: {message}"
        );
    }
}

#[test]
fn check_reports_knowledge_list_and_open_argument_errors_naming_the_argument() {
    let dir = TempDir::new().unwrap();
    let cases = [
        (
            "list missing limit",
            "fn main\n  r = knowledge.list(query: \"q\")\n  give r\n",
            "limit",
        ),
        (
            "list missing query",
            "fn main\n  r = knowledge.list(limit: 5)\n  give r\n",
            "query",
        ),
        (
            "list unknown argument",
            "fn main\n  r = knowledge.list(query: \"q\", limit: 5, foo: 1)\n  give r\n",
            "foo",
        ),
        (
            "list duplicate argument",
            "fn main\n  r = knowledge.list(query: \"q\", query: \"p\", limit: 5)\n  give r\n",
            "duplicate",
        ),
        (
            "list non-Text query",
            "fn main\n  r = knowledge.list(query: 1, limit: 5)\n  give r\n",
            "query",
        ),
        (
            "list negative limit",
            "fn main\n  r = knowledge.list(query: \"q\", limit: -1)\n  give r\n",
            "limit",
        ),
        (
            "list fractional limit",
            "fn main\n  r = knowledge.list(query: \"q\", limit: 1.5)\n  give r\n",
            "limit",
        ),
        (
            "list non-number limit",
            "fn main\n  r = knowledge.list(query: \"q\", limit: \"5\")\n  give r\n",
            "limit",
        ),
        (
            "list infinite limit",
            "fn main\n  r = knowledge.list(query: \"q\", limit: 1 / 0)\n  give r\n",
            "limit",
        ),
        (
            "list NaN limit",
            "fn main\n  r = knowledge.list(query: \"q\", limit: 0 / 0)\n  give r\n",
            "limit",
        ),
        (
            "open missing max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\")\n  give r\n",
            "max_tokens",
        ),
        (
            "open missing id",
            "fn main\n  r = knowledge.open(max_tokens: 10)\n  give r\n",
            "id",
        ),
        (
            "open unknown argument",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 10, foo: 1)\n  give r\n",
            "foo",
        ),
        (
            "open duplicate argument",
            "fn main\n  r = knowledge.open(id: \"x\", id: \"y\", max_tokens: 10)\n  give r\n",
            "duplicate",
        ),
        (
            "open non-Text id",
            "fn main\n  r = knowledge.open(id: 1, max_tokens: 10)\n  give r\n",
            "id",
        ),
        (
            "open negative max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: -1)\n  give r\n",
            "max_tokens",
        ),
        (
            "open fractional max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 1.5)\n  give r\n",
            "max_tokens",
        ),
        (
            "open non-number max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: \"10\")\n  give r\n",
            "max_tokens",
        ),
        (
            "open infinite max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 1 / 0)\n  give r\n",
            "max_tokens",
        ),
        (
            "open NaN max_tokens",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 0 / 0)\n  give r\n",
            "max_tokens",
        ),
        (
            "supersede missing id",
            "fn main\n  r = knowledge.supersede(content: \"c\")\n  give r\n",
            "id",
        ),
        (
            "supersede missing content",
            "fn main\n  r = knowledge.supersede(id: \"x\")\n  give r\n",
            "content",
        ),
        (
            "supersede unknown argument",
            "fn main\n  r = knowledge.supersede(id: \"x\", content: \"c\", foo: 1)\n  give r\n",
            "foo",
        ),
        (
            "supersede duplicate argument",
            "fn main\n  r = knowledge.supersede(id: \"x\", id: \"y\", content: \"c\")\n  give r\n",
            "duplicate",
        ),
        (
            "supersede non-Text id",
            "fn main\n  r = knowledge.supersede(id: 1, content: \"c\")\n  give r\n",
            "`id`",
        ),
        (
            "supersede non-Text content",
            "fn main\n  r = knowledge.supersede(id: \"x\", content: 1)\n  give r\n",
            "`content`",
        ),
    ];

    for (name, source, needle) in cases {
        let output = check_program(
            dir.path(),
            &format!("check-{}.forge", name.replace(' ', "-")),
            source,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: expected forge check failure; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = parse_json(&output);
        assert_eq!(doc["status"], "error", "{name}: {doc}");
        let diags = doc["data"]["diagnostics"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: no diagnostics: {doc}"));
        let messages = diags
            .iter()
            .filter_map(|d| d["message"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            messages.contains(needle),
            "{name}: diagnostics must name `{needle}`: {messages}"
        );
        assert!(
            diags.iter().any(|d| d["code"] == "E014"),
            "{name}: expected E014: {diags:?}"
        );
    }
}

// ── knowledge.supersede (#604) ──────────────────────────────────────────────

#[test]
fn knowledge_supersede_works_with_try_or_and_returns_exact_id() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("ks"));
    seed_store(Path::new(&store), None, &["OLDONLY alpha beta"]);

    let handler = r#"    refs = knowledge.list(query: "OLDONLY", limit: 1)
    old_id = refs[0].id
    new_id = knowledge.supersede(id: old_id, content: "NEWONLY alpha beta")
    say "NEW:{new_id}"
    same = knowledge.supersede(id: new_id, content: "NEWONLY alpha beta")
    say "SAME:{same}"
    stale = try knowledge.open(id: old_id, max_tokens: 100) or "SUPERSEDED"
    say "OPENOLD:{stale}"
    again = try knowledge.supersede(id: old_id, content: "THIRD") or "ALREADY"
    say "AGAIN:{again}"
    missing = try knowledge.supersede(id: "no-such-id", content: "X") or "UNKNOWN"
    say "MISSING:{missing}"
    remaining = knowledge.list(query: "OLDONLY", limit: 5)
    say "LIST:{remaining.length}"
    found = recall "NEWONLY"
    when found.sure -> say "RECALL:{found}"
    else -> say "RECALL_ELSE:{found}"
    queried = knowledge.query(query: "NEWONLY", max_tokens: 100)
    when queried.sure -> say "QUERY:{queried}"
    else -> say "QUERY_ELSE:{queried}"
    old_query = knowledge.query(query: "OLDONLY", max_tokens: 100)
    when old_query.unreliable -> say "OLDQUERY:EMPTY:{old_query}"
    else -> say "OLDQUERY:UNEXPECTED:{old_query}"
"#;
    let output = run_program(
        dir.path(),
        "supersede.forge",
        &agent_source(&store, None, handler),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "forge run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&output);
    assert_eq!(doc["status"], "success", "unexpected envelope: {doc}");
    let lines = say_lines(&doc);
    let new_id = line_starting(&lines, "NEW:").strip_prefix("NEW:").unwrap();
    assert!(
        !new_id.is_empty(),
        "supersede must return the new id: {lines:?}"
    );
    assert_eq!(line_starting(&lines, "SAME:"), format!("SAME:{new_id}"));
    assert_eq!(line_starting(&lines, "OPENOLD:"), "OPENOLD:SUPERSEDED");
    assert_eq!(line_starting(&lines, "AGAIN:"), "AGAIN:ALREADY");
    assert_eq!(line_starting(&lines, "MISSING:"), "MISSING:UNKNOWN");
    assert_eq!(line_starting(&lines, "LIST:"), "LIST:0");
    assert_eq!(
        line_starting(&lines, "RECALL:"),
        "RECALL:NEWONLY alpha beta"
    );
    assert_eq!(line_starting(&lines, "QUERY:"), "QUERY:NEWONLY alpha beta");
    assert_eq!(line_starting(&lines, "OLDQUERY:"), "OLDQUERY:EMPTY:");
    assert!(
        lines.iter().all(|line| !line.contains("OLDONLY")),
        "superseded text must not be returned: {lines:?}"
    );
}

#[test]
fn knowledge_supersede_export_and_import_see_only_current_entries() {
    let dir = TempDir::new().unwrap();
    let store_path = dir.path().join("source-store");
    let store = shell_path(&store_path);
    let mut ks = KnowledgeStore::new_scoped(&store, None, Some(100), None).unwrap();
    ks.learn_direct("OLDONLY superseded export fact", None, Some(1.0))
        .unwrap();
    let old_id = ks.export_entries()[0].id.clone();
    let new_id = ks
        .supersede(&old_id, "NEWONLY current export fact", Some(1.0))
        .unwrap();

    let program = write_program(
        dir.path(),
        "export-agent.forge",
        &format!(
            "agent keeper\n  knowledge store: \"{store}\"\n  on start\n    retire\n\nfn main\n"
        ),
    );
    let pkg = dir.path().join("keeper.forgepkg.json");
    let mut export = Command::new(env!("CARGO_BIN_EXE_forge"));
    export
        .arg("export")
        .arg("--json")
        .arg(&program)
        .arg("--output")
        .arg(&pkg);
    clean_env(&mut export, dir.path());
    let exported = export.output().expect("run forge export");
    assert_eq!(
        exported.status.code(),
        Some(0),
        "forge export failed: stdout={} stderr={}",
        String::from_utf8_lossy(&exported.stdout),
        String::from_utf8_lossy(&exported.stderr)
    );
    let pkg_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let exported_entries = pkg_json["knowledge"].as_array().unwrap();
    assert_eq!(exported_entries.len(), 1, "package: {pkg_json}");
    assert_eq!(exported_entries[0]["id"], new_id.as_str());
    assert_eq!(
        exported_entries[0]["content"],
        "NEWONLY current export fact"
    );

    let target = dir.path().join("target-store");
    let mut import = Command::new(env!("CARGO_BIN_EXE_forge"));
    import
        .arg("import")
        .arg("--json")
        .arg(&pkg)
        .arg("--into")
        .arg(&target);
    clean_env(&mut import, dir.path());
    let imported = import.output().expect("run forge import");
    assert_eq!(
        imported.status.code(),
        Some(0),
        "forge import failed: stdout={} stderr={}",
        String::from_utf8_lossy(&imported.stdout),
        String::from_utf8_lossy(&imported.stderr)
    );
    let doc = parse_json(&imported);
    assert_eq!(doc["data"]["imported"], 1, "unexpected envelope: {doc}");

    let mut reloaded = KnowledgeStore::new(&shell_path(&target), Some(100), None).unwrap();
    assert_eq!(reloaded.entry_count(), 1);
    assert_eq!(
        reloaded.export_entries()[0].content,
        "NEWONLY current export fact"
    );
    assert_eq!(reloaded.recall("OLDONLY", 1000).confidence, Some(0.0));
    assert!(format!("{}", reloaded.recall("NEWONLY", 1000).value)
        .contains("NEWONLY current export fact"));
}
