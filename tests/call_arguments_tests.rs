// Issue #921: task, pure and flow calls bind labeled arguments by parameter
// name and are checked against the declared parameters.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use forge::ast::Program;
use forge::checker::check_all;
use forge::diagnostic::Diagnostic;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::parser::parse;
use forge::runtime::executor::{RuntimeError, TaskExecutor};

// ── Helpers ──────────────────────────────────────────────────────

fn parse_ok(src: &str) -> Program {
    parse(src).unwrap_or_else(|e| panic!("parse failed for:\n{src}\n{e:?}"))
}

fn check(src: &str) -> Vec<Diagnostic> {
    check_all(&parse_ok(src), "test.forge")
}

fn codes(ds: &[Diagnostic]) -> Vec<&str> {
    ds.iter().map(|d| d.code).collect()
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

async fn run_program(src: &str) -> (Option<RuntimeError>, Vec<String>) {
    let program = parse_ok(src);
    let executor = TaskExecutor::new(program, mock_registry(), None).with_stdout_echo(false);
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result.err(), outputs)
}

fn forge_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(dir)
        .args(args)
        .env("HOME", dir)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .expect("failed to execute forge binary")
}

fn declaration(kind: &str) -> String {
    match kind {
        "task" => "task minus\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a - b\n".to_string(),
        "pure" => "pure minus\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a - b\n".to_string(),
        "flow" => "flow minus\n  needs a: Number, b: Number\n  gives Number\n  stage calc\n    give a - b\n".to_string(),
        other => panic!("unknown callable kind: {other}"),
    }
}

// ── Runtime binding ──────────────────────────────────────────────

#[tokio::test]
async fn runtime_reordered_labels_bind_task_pure_and_flow_by_name() {
    let src = r#"
pure sub_pure
  needs a: Number, b: Number
  gives Number
  do
    give a - b

task sub_task
  needs a: Number, b: Number
  gives Number
  do
    give a - b

flow sub_flow
  needs a: Number, b: Number
  gives Number
  stage calc
    give a - b

fn main
  say sub_pure(b: 1, a: 10)
  say sub_task(b: 2, a: 10)
  say sub_flow(b: 3, a: 10)
"#;
    let (err, outputs) = run_program(src).await;
    assert!(err.is_none(), "run failed: {err:?}");
    assert_eq!(outputs, ["9", "8", "7"]);
}

#[tokio::test]
async fn runtime_positional_then_labeled_and_evaluation_in_source_order() {
    let src = r#"
task mark
  needs tag: Text
  gives Text
  do
    say "eval-{tag}"
    give tag

pure pair
  needs a: Text, b: Text
  gives Text
  do
    give a + "|" + b

fn main
  first = pair(mark("first"), b: mark("second"))
  say first
  second = pair(b: mark("third"), a: mark("fourth"))
  say second
"#;
    let (err, outputs) = run_program(src).await;
    assert!(err.is_none(), "run failed: {err:?}");
    assert_eq!(
        outputs,
        [
            "eval-first",
            "eval-second",
            "first|second",
            "eval-third",
            "eval-fourth",
            "fourth|third",
        ]
    );
}

#[tokio::test]
async fn runtime_piped_call_binds_reordered_labeled_arguments() {
    let src = r#"
pure both
  needs a: Text, b: Text
  gives Text
  do
    give a + "|" + b

fn main
  say "pipe" >> both(b: _pipe, a: "left")
"#;
    let (err, outputs) = run_program(src).await;
    assert!(err.is_none(), "run failed: {err:?}");
    assert_eq!(outputs, ["left|pipe"]);
}

#[tokio::test]
async fn runtime_rejects_binding_faults_without_checker() {
    let base = "pure minus\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a - b\n\nfn main\n  say ";
    let cases: &[(&str, &[&str])] = &[
        (
            "minus(zzz: 10, a: 1, b: 2)",
            &["minus", "unknown parameter `zzz`"],
        ),
        (
            "minus(a: 1, a: 2, b: 3)",
            &["minus", "parameter `a` given more than once"],
        ),
        (
            "minus(a: 1, 2)",
            &["minus", "positional argument after labeled argument `a`"],
        ),
        ("minus(1)", &["minus", "missing argument for parameter `b`"]),
        (
            "minus(1, 2, 3)",
            &[
                "minus",
                "too many arguments",
                "expected 2 arguments (`a`, `b`), got 3",
            ],
        ),
    ];
    for (call, needles) in cases {
        let src = format!("{base}{call}\n");
        let (err, _) = run_program(&src).await;
        let Some(RuntimeError::CallArgumentError(message)) = err else {
            panic!("expected a call argument error for {call}, got {err:?}");
        };
        for needle in *needles {
            assert!(
                message.contains(needle),
                "{call}: runtime error must name `{needle}`: {message}"
            );
        }
    }
}

#[tokio::test]
async fn runtime_rejects_invalid_arguments_for_task_pure_and_flow() {
    for kind in ["task", "pure", "flow"] {
        let src = format!("{}\nfn main\n  say minus(1)\n", declaration(kind));
        let (err, _) = run_program(&src).await;
        match err {
            Some(RuntimeError::CallArgumentError(message)) => {
                assert!(message.contains("minus"), "{kind}: {message}");
                assert!(message.contains("parameter `b`"), "{kind}: {message}");
            }
            other => panic!("{kind}: expected a call argument error, got {other:?}"),
        }
    }
}

// ── Checker: accepted calls ──────────────────────────────────────

#[test]
fn checker_accepts_reordered_and_positional_then_labeled_calls() {
    for kind in ["task", "pure", "flow"] {
        let src = format!(
            "{}\nfn main\n  say minus(b: 1, a: 10)\n  say minus(10, b: 1)\n",
            declaration(kind)
        );
        let ds = check(&src);
        assert!(ds.is_empty(), "{kind}: expected no diagnostics: {ds:?}");
    }
}

#[test]
fn checker_accepts_piped_call_and_unknown_argument_types() {
    let piped = r#"
pure both
  needs a: Text, b: Text
  gives Text
  do
    give a + "|" + b

fn main
  say "pipe" >> both(b: _pipe, a: "left")
"#;
    let ds = check(piped);
    assert!(ds.is_empty(), "piped call: {ds:?}");

    let untyped_call = r#"
task raw
  do
    give "not typed"

pure consume
  needs n: Number
  gives Number
  do
    give n

fn main
  say consume(raw())
"#;
    let ds = check(untyped_call);
    assert!(ds.is_empty(), "untyped call argument: {ds:?}");

    let unknown_param_type = r#"
pure consume
  needs x: Missing
  gives Text
  do
    give "ok"

fn main
  say consume(42)
"#;
    let ds = check(unknown_param_type);
    assert!(ds.is_empty(), "unknown parameter type: {ds:?}");
}

#[test]
fn checker_ignores_array_sizes_in_argument_types() {
    let src = r#"
pure count
  needs xs: Text[9]
  gives Number
  do
    give xs.len

fn main
  say count(["a", "b"])
"#;
    let ds = check(src);
    assert!(ds.is_empty(), "{ds:?}");
}

// ── Checker: E175 binding errors ─────────────────────────────────

#[test]
fn checker_reports_each_binding_fault_as_e175_naming_callee_and_parameter() {
    let base = "pure minus\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a - b\n\nfn main\n  say ";
    let cases: &[(&str, &[&str])] = &[
        (
            "minus(zzz: 10, a: 1, b: 2)",
            &["call to `minus`", "unknown parameter `zzz`"],
        ),
        (
            "minus(a: 1, a: 2, b: 3)",
            &["call to `minus`", "parameter `a` given more than once"],
        ),
        (
            "minus(a: 1, 2)",
            &[
                "call to `minus`",
                "positional argument after labeled argument `a`",
            ],
        ),
        (
            "minus(1)",
            &["call to `minus`", "missing argument for parameter `b`"],
        ),
        (
            "minus(1, 2, 3)",
            &[
                "call to `minus`",
                "too many arguments",
                "expected 2 arguments (`a`, `b`), got 3",
            ],
        ),
    ];
    for (call, needles) in cases {
        let src = format!("{base}{call}\n");
        let ds = check(&src);
        assert!(!ds.is_empty(), "{call}: expected a diagnostic");
        assert!(
            ds.iter().all(|d| d.code == "E175"),
            "{call}: expected only E175: {ds:?}"
        );
        let messages = ds
            .iter()
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for needle in *needles {
            assert!(
                messages.contains(needle),
                "{call}: diagnostics must name `{needle}`: {messages}"
            );
        }
    }
}

#[test]
fn checker_checks_binding_errors_for_task_pure_and_flow() {
    for kind in ["task", "pure", "flow"] {
        let src = format!(
            "{}\nfn main\n  say minus(zzz: 1, a: 2, b: 3)\n",
            declaration(kind)
        );
        let ds = check(&src);
        assert_eq!(codes(&ds), ["E175"], "{kind}: {ds:?}");
        assert!(ds[0].message.contains("call to `minus`"), "{kind}: {ds:?}");
        assert!(
            ds[0].message.contains("unknown parameter `zzz`"),
            "{kind}: {ds:?}"
        );
    }
}

// ── Checker: E176 type mismatches ────────────────────────────────

#[test]
fn checker_reports_type_mismatch_as_e176_naming_callee_and_parameter() {
    let base = "pure minus\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a - b\n\nfn main\n  say ";
    let cases: &[(&str, &[&str])] = &[
        (
            "minus(\"ten\", 1)",
            &[
                "call to `minus`",
                "parameter `a`",
                "type `Text`",
                "expected `Number`",
            ],
        ),
        (
            "minus(b: \"one\", a: 10)",
            &[
                "call to `minus`",
                "parameter `b`",
                "type `Text`",
                "expected `Number`",
            ],
        ),
    ];
    for (call, needles) in cases {
        let src = format!("{base}{call}\n");
        let ds = check(&src);
        assert_eq!(codes(&ds), ["E176"], "{call}: {ds:?}");
        for needle in *needles {
            assert!(
                ds[0].message.contains(needle),
                "{call}: message must name `{needle}`: {}",
                ds[0].message
            );
        }
    }
}

#[test]
fn checker_checks_argument_types_for_task_pure_and_flow() {
    for kind in ["task", "pure", "flow"] {
        let src = format!("{}\nfn main\n  say minus(\"ten\", 1)\n", declaration(kind));
        let ds = check(&src);
        assert_eq!(codes(&ds), ["E176"], "{kind}: {ds:?}");
        assert!(ds[0].message.contains("call to `minus`"), "{kind}: {ds:?}");
        assert!(ds[0].message.contains("parameter `a`"), "{kind}: {ds:?}");
    }
}

// ── Multi-file checking ──────────────────────────────────────────

#[test]
fn multi_file_merge_resolves_calls_into_another_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("lib.forge"), declaration("pure")).expect("write lib");
    std::fs::write(
        tmp.path().join("good.forge"),
        "fn main\n  say minus(b: 1, a: 10)\n",
    )
    .expect("write good");
    std::fs::write(tmp.path().join("bad.forge"), "fn main\n  say minus(b: 1)\n")
        .expect("write bad");

    let good = forge_in(tmp.path(), &["check", "--merge", "lib.forge", "good.forge"]);
    assert_eq!(
        good.status.code(),
        Some(0),
        "merged check must resolve the call in the other file; stderr: {}",
        String::from_utf8_lossy(&good.stderr)
    );

    let bad = forge_in(
        tmp.path(),
        &["check", "--json", "--merge", "lib.forge", "bad.forge"],
    );
    assert_eq!(
        bad.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&bad.stdout)
        .unwrap_or_else(|e| panic!("not JSON: {e}: {}", String::from_utf8_lossy(&bad.stdout)));
    let diagnostics = doc["data"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no diagnostics: {doc}"));
    let diag = diagnostics
        .iter()
        .find(|d| d["code"] == "E175")
        .unwrap_or_else(|| panic!("expected E175 in the calling file: {diagnostics:?}"));
    assert_eq!(diag["file"], "bad.forge", "{diag}");
    let message = diag["message"].as_str().unwrap_or_default();
    assert!(message.contains("call to `minus`"), "{message}");
    assert!(
        message.contains("missing argument for parameter `a`"),
        "{message}"
    );
}

// ── Explain text ─────────────────────────────────────────────────

#[test]
fn explain_covers_call_argument_codes() {
    for (code, needles) in [
        ("E175", &["task", "labeled", "runtime"][..]),
        ("E176", &["type", "unknown type", "Number"][..]),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .args(["explain", code])
            .output()
            .expect("failed to execute forge explain");
        assert!(
            output.status.success(),
            "forge explain {code} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(code), "{stdout}");
        assert!(
            stdout.contains("Wrong:") && stdout.contains("Right:"),
            "{stdout}"
        );
        for needle in needles {
            assert!(
                stdout.contains(needle),
                "{code}: missing `{needle}`: {stdout}"
            );
        }
    }
}
