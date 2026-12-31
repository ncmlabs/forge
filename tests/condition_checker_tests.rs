// FORGE transition condition checker tests (#835) — compile-time rules for
// `when` on state transitions.

use forge::checker::check_all;
use forge::checker::pure_checker::{check as check_pure, CheckError};
use forge::compose::SourceFile;
use forge::diagnostic::{Diagnostic, DiagnosticKind};
use forge::parser::parse;

fn check(source: &str) -> Vec<Diagnostic> {
    let program = parse(source).expect("test source must parse");
    check_all(&program, "test.forge")
}

fn errors(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags
        .iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Error))
        .collect()
}

fn condition_diags(condition: &str) -> Vec<Diagnostic> {
    check(&format!(
        "states Phase\n  idle -> busy when {condition}\n  busy -> idle\n"
    ))
}

fn check_merged(sources: &[(&str, &str)]) -> Vec<Diagnostic> {
    let source_files: Vec<SourceFile> = sources
        .iter()
        .map(|(path, src)| SourceFile {
            path: path.to_string(),
            source: src.to_string(),
            program: parse(src).unwrap(),
        })
        .collect();
    let composed = forge::compose::merge_programs(&source_files).unwrap();
    forge::checker::check_all(&composed.program, "merged.forge")
}

// ── Rule 1: names visible to a condition ─────────────────────

#[test]
fn bare_names_in_a_condition_are_rejected_with_a_memory_hint() {
    let source = r#"
states Phase
  idle -> busy when ready
  busy -> idle when score >= 40

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go(ready: Bool)
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 2, "got: {diags:?}");
    assert!(errs.iter().all(|d| d.code == "E046"));
    let ready = errs.iter().find(|d| d.message.contains("`ready`")).unwrap();
    assert!(
        ready
            .help
            .as_deref()
            .is_some_and(|h| h.contains("memory.ready")),
        "expected a memory.ready hint: {ready:?}"
    );
    let score = errs.iter().find(|d| d.message.contains("`score`")).unwrap();
    assert!(
        score.help.as_deref().is_some_and(|h| h.contains("memory.")),
        "expected a memory hint: {score:?}"
    );
}

#[test]
fn lifecycle_and_state_names_are_rejected_in_a_condition() {
    let source = r#"
states Phase
  idle -> busy when lifecycle == idle
  busy -> idle
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 2, "got: {diags:?}");
    assert!(errs.iter().all(|d| d.code == "E046"));
    assert!(errs.iter().any(|d| d.message.contains("lifecycle")));
    assert!(errs.iter().any(|d| d.message.contains("state name `idle`")));
}

#[test]
fn memory_is_only_allowed_as_a_direct_field_access() {
    let source = r#"
states Phase
  idle -> busy when memory
  busy -> done when memory["ready"]
  done -> idle when (memory).ready
  idle -> done when memory.ready
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 3, "got: {diags:?}");
    assert!(errs.iter().all(|d| d.code == "E046"));
    assert!(errs.iter().all(|d| d.message.contains("memory")));
}

#[test]
fn capitalized_names_in_a_condition_must_be_declared_variants() {
    let source = r#"
states Phase
  idle -> busy when Ready
  busy -> idle when Winner

pure pick
  needs x: Text
  gives Winner or Draw or Continue
  do
    give Draw

agent worker
  lifecycle: Phase
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, "E046");
    assert!(errs[0].message.contains("Ready"));
}

#[test]
fn declared_variants_and_their_constructors_are_allowed_in_conditions() {
    let source = r#"
states Phase
  idle -> busy when Winner(memory.ready)
  busy -> idle

pure pick
  needs x: Text
  gives Winner or Draw or Continue
  do
    give Draw

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert!(errs.is_empty(), "got: {diags:?}");
}

#[test]
fn pure_functions_and_pure_builtins_are_allowed_in_conditions() {
    let source = r#"
states Phase
  idle -> busy when pick(memory.score) and text.to_number("3") > 0
  busy -> idle

pure pick
  needs n: Number
  gives Bool
  do
    give n > 0

agent worker
  lifecycle: Phase
  memory
    score: Number
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert!(errs.is_empty(), "got: {diags:?}");
}

// ── Rule 6: memory fields of bound agents ────────────────────

#[test]
fn declared_memory_field_in_a_bound_agent_passes() {
    let source = r#"
states Phase
  idle -> busy when memory.score >= 40
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    score: Number
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert!(errs.is_empty(), "got: {diags:?}");
}

#[test]
fn undeclared_memory_field_names_each_lacking_bound_agent() {
    let source = r#"
states Phase
  idle -> busy when memory.score > 0 and memory.score < 100
  busy -> idle

agent good
  lifecycle: Phase
  memory
    score: Number
  on go
    requires lifecycle == idle
    transition to busy

agent bad
  lifecycle: Phase
  memory
    other: Number
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, "E047");
    assert!(errs[0].message.contains("memory.score"));
    assert!(errs[0].message.contains("`bad`"));
    assert!(!errs[0].message.contains("`good`"));
    assert!(errs[0].message.contains("condition"));
}

#[test]
fn unbound_states_block_skips_the_memory_field_check() {
    let source = r#"
states Phase
  idle -> busy when memory.missing > 0 and stray > 0
  busy -> idle
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, "E046");
    assert!(errs[0].message.contains("stray"));
}

#[test]
fn merged_files_bind_agents_to_states_for_memory_checks() {
    let states_src = r#"
states MasteryLevel
  novice -> apprentice when memory.score >= 40
  apprentice -> expert when memory.score >= 90
  expert -> expert
"#;
    let agent_src = r#"
agent learner
  lifecycle: MasteryLevel
  memory
    score: Number
  on progress(msg: Text)
    requires lifecycle == novice
    transition to apprentice
"#;
    let diags = check_merged(&[("states.forge", states_src), ("agent.forge", agent_src)]);
    let errs = errors(&diags);
    assert!(errs.is_empty(), "got: {diags:?}");

    let broken_agent = r#"
agent learner
  lifecycle: MasteryLevel
  memory
    other: Number
  on progress(msg: Text)
    requires lifecycle == novice
    transition to apprentice
"#;
    let diags = check_merged(&[("states.forge", states_src), ("agent.forge", broken_agent)]);
    let errs = errors(&diags);
    // One E047 per transition condition that reads the missing field.
    assert_eq!(errs.len(), 2, "got: {diags:?}");
    assert!(errs.iter().all(|d| d.code == "E047"));
    assert!(errs.iter().all(|d| d.message.contains("learner")));
    assert!(errs.iter().all(|d| d.message.contains("memory.score")));
}

// ── Rule 6: forbidden operations (E048) ──────────────────────

#[test]
fn forbidden_operations_in_conditions_are_e048() {
    let cases = [
        ("reason \"go\"", "reason"),
        ("classify \"text\" into [\"a\"]", "classify"),
        ("search \"q\"", "search"),
        ("recall \"q\"", "recall"),
        ("exec \"ls\"", "exec"),
        ("command \"ls\"", "command"),
        ("try 1 or 2", "try...or"),
        ("skill.analyzer.run(\"x\")", "skill"),
        ("web.fetch(\"https://example.com\")", "web.fetch"),
    ];
    for (condition, needle) in cases {
        let diags = condition_diags(condition);
        let errs = errors(&diags);
        assert_eq!(errs.len(), 1, "condition `{condition}` got: {diags:?}");
        assert_eq!(
            errs[0].code, "E048",
            "condition `{condition}` got: {diags:?}"
        );
        assert!(
            errs[0].message.contains("condition") && errs[0].message.contains(needle),
            "condition `{condition}` message: {}",
            errs[0].message
        );
        assert!(
            !format!("{:?}", errs[0]).contains("pure function"),
            "condition `{condition}` must not mention pure functions: {:?}",
            errs[0]
        );

        let program = parse(&format!(
            "states Phase\n  idle -> busy when {condition}\n  busy -> idle\n"
        ))
        .unwrap();
        let pure_errors = check_pure(&program);
        assert_eq!(
            pure_errors.len(),
            1,
            "condition `{condition}` pure: {pure_errors:?}"
        );
        assert!(
            matches!(&pure_errors[0], CheckError::ConditionForbidden { .. }),
            "condition `{condition}` pure: {pure_errors:?}"
        );
    }
}

#[test]
fn pool_use_in_a_condition_is_e048() {
    let source = r#"
states Phase
  idle -> busy when workers.send("go") == "ok"
  busy -> idle

task Worker
  needs input: Text
  gives Text
  do
    give input

pool workers
  workers: Worker * 2
  strategy: all
"#;
    let diags = check(source);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, "E048");
    assert!(errs[0].message.contains("condition"));
    assert!(errs[0].message.contains("workers"));
}

#[test]
fn check_all_reports_each_condition_problem_once() {
    let source = r#"
states Phase
  idle -> busy when reason "go" and stray and stray
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy
"#;
    let program = parse(source).unwrap();
    let diags = check_all(&program, "test.forge");
    let errs = errors(&diags);
    assert_eq!(
        errs.len(),
        2,
        "each problem must be reported once: {diags:?}"
    );
    assert_eq!(errs.iter().filter(|d| d.code == "E046").count(), 1);
    assert_eq!(errs.iter().filter(|d| d.code == "E048").count(), 1);

    let states_diags = forge::checker::states_checker::check(&program, "test.forge");
    let states_errs = errors(&states_diags);
    assert_eq!(states_errs.len(), 1, "got: {states_diags:?}");
    assert_eq!(states_errs[0].code, "E046");

    let pure_errors = check_pure(&program);
    assert_eq!(pure_errors.len(), 1, "got: {pure_errors:?}");
}

#[test]
fn call_resolution_and_removed_syntax_still_apply_in_conditions() {
    let diags = condition_diags("unknown_helper(1) > 0");
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, "E160");

    let diags = condition_diags("\"{!1}\" == \"x\"");
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.code == "E163"),
        "expected E163, got: {diags:?}"
    );
}

// ── Rule 6: cross-boundary references ────────────────────────

fn assert_condition_boundary_error(
    file_boundary: &str,
    condition: &str,
    declared_boundary: &str,
    symbol: &str,
    expected: &str,
) {
    let main_src = format!(
        "#! boundary: {file_boundary}\n\nstates Phase\n  idle -> busy when {condition}\n  busy -> idle\n"
    );
    let declared_src = format!(
        "#! boundary: {declared_boundary}\n\npure {symbol}\n  needs x: Text\n  gives Text\n  do\n    give x\n"
    );
    let main_prog = parse(&main_src).expect("main source parses");
    let declared_prog = parse(&declared_src).expect("declared source parses");
    let diags = forge::checker::boundary_checker::check(&[
        (&main_prog, "main.forge"),
        (&declared_prog, "other.forge"),
    ]);
    let errs = errors(&diags);
    assert_eq!(errs.len(), 1, "got: {diags:?}");
    assert_eq!(errs[0].code, expected, "got: {diags:?}");
    assert!(errs[0].message.contains(symbol));
    assert_eq!(errs[0].file, "main.forge");
}

#[test]
fn condition_referencing_a_forbidden_boundary_symbol_is_an_error() {
    assert_condition_boundary_error(
        "client",
        "server_fn(\"x\") == \"x\"",
        "server",
        "server_fn",
        "E058",
    );
    assert_condition_boundary_error(
        "server",
        "client_fn(\"x\") == \"x\"",
        "client",
        "client_fn",
        "E059",
    );
    assert_condition_boundary_error(
        "shared",
        "server_fn(\"x\") == \"x\"",
        "server",
        "server_fn",
        "E060",
    );
    assert_condition_boundary_error(
        "shared",
        "client_fn(\"x\") == \"x\"",
        "client",
        "client_fn",
        "E061",
    );
}
