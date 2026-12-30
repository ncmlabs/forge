//! Every command that starts or estimates a program blocks on the static
//! check before anything runs (#815): one faulty program — `E030` (a pure
//! function using `reason`), `E020` (an unchecked oracle result) and `E170`
//! (a duplicate declaration) — against each command, plus a warnings-only
//! program that must still run and a skill program that must check and run.
//!
//! Every test runs the real binary in a scratch directory with its own HOME
//! and the mock provider, so no ambient config or API key can leak in.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const FAULTY: &str = r#"pure price
  needs total: Number
  gives Text
  do
    give reason "price for {total}?"

task analyze
  needs topic: Text
  gives Text
  do
    result = reason "analyze {topic}"
    give result

task analyze
  needs topic: Text
  gives Text
  do
    give "duplicate"

agent shop
  on ask(q: Text)
    say price(5)
"#;

/// `done` has no outgoing transitions: exactly one `W041` warning, no errors.
const WARNINGS_ONLY: &str = r#"states Phase
  idle -> done

agent greeter
  lifecycle: Phase
  on start
    say "hello"
"#;

fn scratch_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("create scratch dir")
}

fn forge(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(dir)
        .args(args)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .expect("failed to execute forge binary")
}

fn forge_stdin(dir: &Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(dir)
        .args(args)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute forge binary");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(stdin.as_bytes())
        .expect("write child stdin");
    child
        .wait_with_output()
        .expect("failed to execute forge binary")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn assert_exit(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "exit code mismatch; stderr: {}",
        stderr_of(output)
    );
}

fn write_faulty(dir: &Path) -> PathBuf {
    let path = dir.join("faulty.forge");
    std::fs::write(&path, FAULTY).expect("write faulty program");
    path
}

/// All three codes on stderr, no handler output, no store created.
fn assert_blocked_human(output: &Output, command: &str) {
    assert_exit(output, 1);
    let stderr = stderr_of(output);
    for code in ["[E030]", "[E020]", "[E170]"] {
        assert!(stderr.contains(code), "expected {code} on stderr: {stderr}");
    }
    assert!(
        stderr.contains(&format!(
            "{command} blocked: 3 error(s); nothing was executed"
        )),
        "expected blocked line on stderr: {stderr}"
    );
    assert!(
        !stdout_of(output).contains("mock response"),
        "handler output leaked: {}",
        stdout_of(output)
    );
}

/// Codes on stderr and exit 1, without the blocked line `run`/`send` print:
/// the dry run and `cost` report diagnostics and stop, as they always did.
fn assert_diagnostics_block(output: &Output) {
    assert_exit(output, 1);
    let stderr = stderr_of(output);
    for code in ["[E030]", "[E020]", "[E170]"] {
        assert!(stderr.contains(code), "expected {code} on stderr: {stderr}");
    }
    assert!(
        !stdout_of(output).contains("mock response"),
        "handler output leaked: {}",
        stdout_of(output)
    );
}

#[test]
fn faulty_program_is_blocked_by_run_trace_test_dry_run_and_cost() {
    let dir = scratch_dir();
    write_faulty(dir.path());

    assert_blocked_human(&forge(dir.path(), &["run", "faulty.forge"]), "run");
    assert_blocked_human(&forge(dir.path(), &["trace", "faulty.forge"]), "trace");
    assert_diagnostics_block(&forge(dir.path(), &["run", "--dry-run", "faulty.forge"]));
    assert_diagnostics_block(&forge(dir.path(), &["cost", "faulty.forge"]));

    // `forge test` replays only with a fixtures file present; an empty one
    // reaches the same check before any replay.
    std::fs::write(
        dir.path().join("faulty.forge.fixtures.json"),
        r#"{"version":1,"calls":[]}"#,
    )
    .expect("write fixtures");
    assert_blocked_human(&forge(dir.path(), &["test", "faulty.forge"]), "test");
}

#[test]
fn faulty_program_is_blocked_by_serve_and_build() {
    let dir = scratch_dir();
    write_faulty(dir.path());

    let serve = forge(dir.path(), &["serve", "--port", "18099", "faulty.forge"]);
    assert_exit(&serve, 1);
    let stderr = stderr_of(&serve);
    assert!(
        stderr.contains("[E030]") && stderr.contains("diagnostic error(s)"),
        "serve must refuse before starting: {stderr}"
    );

    let build = forge(dir.path(), &["build", "--dry-run", "faulty.forge"]);
    assert_exit(&build, 1);
    // Composition catches the duplicate before the diagnostics render, so
    // the refusal names the duplicate rather than a diagnostic code.
    assert!(
        stderr_of(&build).contains("duplicate symbol `analyze`"),
        "build must refuse: {}",
        stderr_of(&build)
    );
}

#[test]
fn faulty_program_is_blocked_by_send_and_agent_without_storage() {
    let dir = scratch_dir();
    write_faulty(dir.path());

    assert_blocked_human(
        &forge(dir.path(), &["send", "faulty.forge", "ask", "hi"]),
        "send",
    );
    assert!(
        !dir.path().join(".forge-data").exists(),
        "send opened storage"
    );

    assert_blocked_human(
        &forge_stdin(dir.path(), &["agent", "faulty.forge"], "ask hi\nquit\n"),
        "agent",
    );
    assert!(
        !dir.path().join(".forge-data").exists(),
        "agent opened storage"
    );
}

#[test]
fn faulty_program_json_envelopes_carry_the_codes() {
    let dir = scratch_dir();
    write_faulty(dir.path());

    for args in [
        &["send", "--json", "faulty.forge", "ask", "hi"][..],
        &["cost", "--json", "faulty.forge"][..],
        &["run", "--json", "faulty.forge"][..],
        &["run", "--dry-run", "--json", "faulty.forge"][..],
        &["check", "--json", "faulty.forge"][..],
    ] {
        let output = forge(dir.path(), args);
        assert_exit(&output, 1);
        let doc: serde_json::Value = serde_json::from_str(&stdout_of(&output))
            .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {output:?}"));
        assert_eq!(doc["status"], "error", "args {args:?}: {doc}");
        let diagnostics = doc["data"]["diagnostics"]
            .as_array()
            .expect("diagnostics array");
        let codes: Vec<&str> = diagnostics
            .iter()
            .map(|d| d["code"].as_str().expect("diagnostic code"))
            .collect();
        for expected in ["E030", "E020", "E170"] {
            assert!(codes.contains(&expected), "args {args:?}: codes {codes:?}");
        }
        if args[0] == "send" {
            assert_eq!(
                doc["data"]["blocked"], true,
                "send must report blocked: {doc}"
            );
        }
    }
}

#[test]
fn warnings_only_program_runs_in_send_and_agent() {
    let dir = scratch_dir();
    std::fs::write(dir.path().join("warn.forge"), WARNINGS_ONLY).expect("write program");

    let send = forge(dir.path(), &["send", "warn.forge", "start"]);
    assert_exit(&send, 0);
    assert!(
        stdout_of(&send).contains("hello"),
        "handler did not run: {send:?}"
    );
    assert!(
        stderr_of(&send).contains("[W041]"),
        "warning not shown: {}",
        stderr_of(&send)
    );

    let send_json = forge(dir.path(), &["send", "--json", "warn.forge", "start"]);
    assert_exit(&send_json, 0);
    let doc: serde_json::Value = serde_json::from_str(&stdout_of(&send_json))
        .expect("send --json stdout is one JSON document");
    assert_eq!(doc["status"], "success", "{doc}");
    let warnings = doc["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1, "{doc}");
    assert!(
        warnings[0].as_str().unwrap().starts_with("W041"),
        "warnings must list W041: {doc}"
    );

    let agent = forge_stdin(dir.path(), &["agent", "warn.forge"], "start\nquit\n");
    assert_exit(&agent, 0);
    assert!(
        stdout_of(&agent).contains("hello"),
        "agent handler did not run: {}",
        stdout_of(&agent)
    );
    assert!(
        stderr_of(&agent).contains("[W041]"),
        "warning not shown: {}",
        stderr_of(&agent)
    );
}

#[test]
fn skill_program_checks_and_runs_in_send() {
    // The manifest beside the file declares `greeter`; the check must know
    // it (bare `forge check` reports E010) and the agent must be able to
    // call it — before, the call failed at runtime with no skill executor.
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skill-project");
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(&project)
        .args(["send", "--json", "skill_only.forge", "start", "alice"])
        .env("HOME", &project)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .expect("failed to execute forge binary");
    assert_exit(&output, 0);
    let doc: serde_json::Value = serde_json::from_str(&stdout_of(&output))
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {output:?}"));
    assert_eq!(doc["status"], "success", "{doc}");
    assert_eq!(doc["data"]["agent"], "greeter", "{doc}");
    assert!(
        doc["data"]["output"]
            .as_array()
            .expect("output array")
            .iter()
            .any(|line| line.as_str().unwrap_or_default().contains("mock response")),
        "skill call did not run: {doc}"
    );
}
