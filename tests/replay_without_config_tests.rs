//! #606 — an all-mock recording replays with no provider configuration.
//!
//! Every test runs the real binary in a cleared environment: only `PATH`
//! survives, `HOME` and the working directory are empty temporary directories,
//! so no `forge.config.toml`, `FORGE_MOCK`/`FORGE_PROVIDER`, or provider
//! credential can be found. The recording alone must drive the replay.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ET: &str = "tests/fixtures/engineering_team";

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn verification() -> PathBuf {
    repo_path(&format!("{ET}/verification.forge"))
}

fn verification_fixture() -> PathBuf {
    repo_path(&format!("{ET}/verification.forge.fixtures.json"))
}

fn verification_expected() -> PathBuf {
    repo_path(&format!("{ET}/verification.expected.txt"))
}

/// `forge` with a cleared environment: `PATH` only, `HOME` → `home`, cwd → `cwd`.
fn forge(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .current_dir(cwd);
    cmd
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// The `--json` envelope on stdout: the CLI's machine-readable result.
fn envelope(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON envelope ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn all_mock_recording_replays_with_no_provider_configuration() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");

    let output = forge(home.path(), cwd.path())
        .args(["test"])
        .arg(verification())
        .arg("--expect")
        .arg(verification_expected())
        .arg("--json")
        .output()
        .expect("forge test --expect");
    assert!(output.status.success(), "{}", stderr_of(&output));
    let env = envelope(&output);
    assert_eq!(env["status"], "success", "{env}");
    assert_eq!(env["data"]["matched"], true, "{env}");

    // Replay spends nothing (Principle III): recorded tokens and cost stay zero.
    let plain = forge(home.path(), cwd.path())
        .args(["test"])
        .arg(verification())
        .arg("--json")
        .output()
        .expect("forge test");
    assert!(plain.status.success(), "{}", stderr_of(&plain));
    let env = envelope(&plain);
    let summary = &env["data"]["summary"];
    assert!(summary["llm_calls"].as_u64().unwrap_or(0) > 0, "{env}");
    assert_eq!(summary["tokens_in"], 0, "{env}");
    assert_eq!(summary["tokens_out"], 0, "{env}");
    assert_eq!(summary["cost_usd"], 0.0, "{env}");
}

#[test]
fn a_changed_expected_line_still_fails_the_replay() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");

    let expected = std::fs::read_to_string(verification_expected()).expect("expected file");
    let changed = expected.replacen(
        "check passed + reviewer sure -> verified",
        "check passed + reviewer sure -> unverified",
        1,
    );
    assert_ne!(changed, expected, "control: the expectation changed");
    let changed_path = cwd.path().join("changed.expected.txt");
    std::fs::write(&changed_path, changed).expect("write changed expectation");

    let output = forge(home.path(), cwd.path())
        .args(["test"])
        .arg(verification())
        .arg("--expect")
        .arg(&changed_path)
        .arg("--json")
        .output()
        .expect("forge test --expect");
    assert!(
        !output.status.success(),
        "one changed expected line must fail: {}",
        stderr_of(&output)
    );
    let env = envelope(&output);
    assert_eq!(env["status"], "error", "{env}");
    assert_eq!(env["data"]["matched"], false, "{env}");
    assert!(
        env["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("output mismatch"),
        "{env}"
    );
}

#[test]
fn a_recording_missing_its_last_call_is_a_fixture_error() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");
    let program = cwd.path().join("verification.forge");
    std::fs::copy(verification(), &program).expect("stage program");

    // Same recording, last call removed: the second call to the recorded
    // prompt has nothing left to replay. Nothing in the cleared environment
    // can construct a live provider, and the error must come from the fixture
    // layer, so no request can have been made.
    let mut fixture: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(verification_fixture()).expect("read fixture"),
    )
    .expect("fixture JSON");
    let calls = fixture["calls"].as_array_mut().expect("calls array");
    assert!(calls.len() >= 2, "control: more than one recorded call");
    calls.pop();
    std::fs::write(
        cwd.path().join("verification.forge.fixtures.json"),
        serde_json::to_string(&fixture).expect("encode fixture"),
    )
    .expect("write trimmed fixture");

    let output = forge(home.path(), cwd.path())
        .args(["test"])
        .arg(&program)
        .arg("--expect")
        .arg(verification_expected())
        .arg("--json")
        .output()
        .expect("forge test --expect");
    assert!(
        !output.status.success(),
        "an exhausted recording is a hard error"
    );
    let message = envelope(&output)["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("no recorded response for provider 'mock'"),
        "the missing call is named by the fixture layer: {message}"
    );
    assert!(
        message.contains("is revision A2 correct?"),
        "the miss names the prompt: {message}"
    );
}

#[test]
fn an_explicit_mock_config_still_replays() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");

    let output = forge(home.path(), cwd.path())
        .env("FORGE_CONFIG", repo_path(&format!("{ET}/mock.config.toml")))
        .args(["test"])
        .arg(verification())
        .arg("--expect")
        .arg(verification_expected())
        .arg("--json")
        .output()
        .expect("forge test --expect");
    assert!(output.status.success(), "{}", stderr_of(&output));
    let env = envelope(&output);
    assert_eq!(env["status"], "success", "{env}");
    assert_eq!(env["data"]["matched"], true, "{env}");
}

#[test]
fn environment_overrides_still_fail_an_all_mock_replay() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");

    // No config, but a stale env override: the fixture fallback must land on
    // the same env-override step every other config load uses.
    let output = forge(home.path(), cwd.path())
        .env("FORGE_STATIC_ROOT", "/tmp")
        .args(["test"])
        .arg(verification())
        .arg("--json")
        .output()
        .expect("forge test");
    assert_eq!(
        output.status.code(),
        Some(1),
        "a stale override must fail the replay: {}",
        stderr_of(&output)
    );
    let env = envelope(&output);
    assert!(
        env["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("FORGE_STATIC_ROOT"),
        "{env}"
    );
}

#[test]
fn an_all_mock_recording_ignores_ambient_provider_configuration() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");
    std::fs::write(
        cwd.path().join("phased.forge"),
        "use\n  llm.reason\n\nfn main\n  verdict = reason \"is revision A2 correct?\" for verify\n  say \"replayed\"\n",
    )
    .expect("write phased program");

    // Record it under the mock provider, so every recorded call names mock.
    let recorded = forge(home.path(), cwd.path())
        .env("FORGE_CONFIG", repo_path(&format!("{ET}/mock.config.toml")))
        .args(["run", "phased.forge", "--record"])
        .output()
        .expect("record run");
    assert!(recorded.status.success(), "{}", stderr_of(&recorded));

    // Replay under a config whose default and phase chain point at an
    // unreachable real provider: the recording still decides.
    let dead = cwd.path().join("dead.config.toml");
    std::fs::write(
        &dead,
        "[llm]\ndefault = \"dead\"\n\n[llm.routing]\nverify = [\"dead\"]\n\n\
         [providers.dead]\ntype = \"openai-compat\"\n\
         base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"dead\"\n",
    )
    .expect("write dead config");

    let replayed = forge(home.path(), cwd.path())
        .env("FORGE_CONFIG", &dead)
        .args(["test", "phased.forge", "--json"])
        .output()
        .expect("replay run");
    assert!(replayed.status.success(), "{}", stderr_of(&replayed));
    let env = envelope(&replayed);
    assert_eq!(env["status"], "success", "{env}");
    assert_eq!(
        env["data"]["output"],
        serde_json::json!(["replayed"]),
        "{env}"
    );
    assert_eq!(env["data"]["summary"]["tokens_in"], 0, "{env}");
}

#[test]
fn an_empty_recording_is_fine_only_without_provider_calls() {
    let home = tempfile::tempdir().expect("home");
    let cwd = tempfile::tempdir().expect("cwd");
    let empty = r#"{"version":1,"calls":[]}"#;

    // A program that calls no provider replays from an empty recording.
    std::fs::write(
        cwd.path().join("silent.forge"),
        "fn main\n  say \"no llm here\"\n",
    )
    .expect("write silent program");
    std::fs::write(cwd.path().join("silent.forge.fixtures.json"), empty)
        .expect("write empty fixture");
    let silent = forge(home.path(), cwd.path())
        .args(["test", "silent.forge", "--json"])
        .output()
        .expect("forge test");
    assert!(silent.status.success(), "{}", stderr_of(&silent));
    assert_eq!(
        envelope(&silent)["data"]["output"],
        serde_json::json!(["no llm here"])
    );

    // An unrecorded call fails in the fixture layer.
    std::fs::copy(verification(), cwd.path().join("calling.forge")).expect("stage program");
    std::fs::write(cwd.path().join("calling.forge.fixtures.json"), empty)
        .expect("write empty fixture");
    let calling = forge(home.path(), cwd.path())
        .args(["test", "calling.forge", "--json"])
        .output()
        .expect("forge test");
    assert!(!calling.status.success(), "an unrecorded call must fail");
    let message = envelope(&calling)["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("no recorded response for provider 'mock'"),
        "{message}"
    );
}
