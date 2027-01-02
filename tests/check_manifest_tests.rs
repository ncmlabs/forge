//! `forge check --manifest` (#495): a project's declared skills must resolve
//! during static checking, and the manifest's sources must be checked exactly
//! as `forge run --manifest` blocks on them — as one composed program, with the
//! resolver and the cross-file boundary check per file (#516), and every
//! diagnostic naming the source file its span belongs to (#519).
//!
//! Every test runs the real binary inside a fixture under `tests/fixtures/`,
//! with no ambient provider or skill configuration: only what a test passes can
//! register a skill.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A self-contained skill project: every source checks clean on its own.
fn project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skill-project")
}

/// A project whose `main.forge` uses a lifecycle declared in `states.forge`.
fn cross_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest-cross-state")
}

/// A project whose second source (`b.forge`) carries the only error.
fn second_source_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest-diag-second")
}

fn forge(args: &[&str]) -> Output {
    forge_in(&project(), args, &[])
}

fn forge_in(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir)
        .args(args)
        // Own HOME so a developer's ~/.forge/config.toml cannot register skills.
        .env("HOME", dir)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("failed to execute forge binary")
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

#[test]
fn without_manifest_a_declared_skill_is_unknown() {
    let output = forge(&["check", "skill_only.forge"]);
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("E010") && stderr.contains("unknown capability 'skill.greeter.hello'"),
        "expected the E010 unknown-capability error: {stderr}"
    );
}

#[test]
fn manifest_resolves_declared_skills_and_checks_its_sources() {
    // No files: every source the manifest declares is checked (per file).
    let output = forge(&["check", "--manifest", "forge.project.toml"]);
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");
}

#[test]
fn manifest_check_passes_what_manifest_run_executes() {
    // The fixture is self-contained per source, so `check --manifest` is OK and
    // `run --manifest` is not blocked by a check error (#495).
    let output = forge(&["check", "--manifest", "forge.project.toml"]);
    assert_exit(&output, 0);

    let run = forge_in(
        &project(),
        &["run", "--manifest", "forge.project.toml"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&run, 0);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("greeter ready"),
        "run should execute the project: {}",
        String::from_utf8_lossy(&run.stdout)
    );
    let stderr = stderr_of(&run);
    assert!(
        !stderr.contains("[E"),
        "run must not be blocked by a check diagnostic: {stderr}"
    );
}

#[test]
fn manifest_sources_are_checked_as_one_composed_program() {
    // `main.forge` uses a lifecycle declared in `states.forge`: no single file
    // can resolve it, but the composed project can (#516). `check --manifest`
    // must not report the false E040 that per-file checking produced, and
    // `run --manifest` must not be blocked by it either.
    let dir = cross_project();
    let check = forge_in(&dir, &["check", "--manifest", "forge.project.toml"], &[]);
    assert_exit(&check, 0);
    let stderr = stderr_of(&check);
    assert!(
        !stderr.contains("E040"),
        "a lifecycle declared in another source must resolve: {stderr}"
    );
    assert_eq!(String::from_utf8_lossy(&check.stdout), "OK\n");

    let run = forge_in(
        &dir,
        &["run", "--manifest", "forge.project.toml"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&run, 0);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("cross-state project ready"),
        "run should execute the project: {}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert!(
        !stderr_of(&run).contains("[E"),
        "run must not be blocked by a check diagnostic: {}",
        stderr_of(&run)
    );
}

#[test]
fn manifest_diagnostic_names_the_second_source_file() {
    // The only error is in `b.forge` (line 7: `lifecycle: Missing`). The merged
    // program's spans are cumulative, so a wrong mapping would name `a.forge`
    // and print a line from the wrong place (#519).
    let dir = second_source_project();
    let output = forge_in(&dir, &["check", "--manifest", "forge.project.toml"], &[]);
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("E040") && stderr.contains("unknown lifecycle `Missing`"),
        "expected the E040 unknown-lifecycle error: {stderr}"
    );
    assert!(
        stderr.contains("b.forge:7:14"),
        "the diagnostic must name b.forge at the offending lifecycle: {stderr}"
    );
    assert!(
        !stderr.contains("a.forge"),
        "the clean first source must not be named: {stderr}"
    );
    assert!(
        stderr.contains("  lifecycle: Missing"),
        "the printed line must be the one in b.forge: {stderr}"
    );
}

#[test]
fn manifest_diagnostic_json_names_the_second_source_file() {
    let dir = second_source_project();
    let output = forge_in(
        &dir,
        &["check", "--manifest", "forge.project.toml", "--json"],
        &[],
    );
    assert_exit(&output, 1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    let diagnostics = doc["data"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no diagnostics array: {doc}"));
    assert_eq!(diagnostics.len(), 1, "{doc}");
    assert_eq!(diagnostics[0]["code"], "E040");
    assert_eq!(diagnostics[0]["file"], "b.forge");
    assert_eq!(diagnostics[0]["line"], 7);
    assert_eq!(diagnostics[0]["col"], 14);
    assert_eq!(diagnostics[0]["message"], "unknown lifecycle `Missing`");
}

#[test]
fn explicit_files_replace_the_manifest_sources() {
    // Skills come from the manifest, but an explicit list is what gets checked.
    let output = forge(&[
        "check",
        "--manifest",
        "forge.project.toml",
        "--json",
        "skill_only.forge",
    ]);
    assert_exit(&output, 0);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    assert_eq!(
        doc["data"]["files"],
        serde_json::json!(["skill_only.forge"])
    );
    assert!(
        !stderr_of(&output).contains("E010"),
        "the declared skill must resolve: {}",
        stderr_of(&output)
    );
}

#[test]
fn manifest_does_not_resolve_an_undeclared_skill() {
    let output = forge(&[
        "check",
        "--manifest",
        "forge.project.toml",
        "undeclared.forge",
    ]);
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("E010") && stderr.contains("unknown capability 'skill.ghost.boo'"),
        "expected the E010 unknown-capability error: {stderr}"
    );
    // The help lists what the manifest did register.
    assert!(
        stderr.contains("available skill capabilities: skill.greeter.hello"),
        "expected the registered capabilities in the help: {stderr}"
    );
}

#[test]
fn manifest_check_keeps_the_json_envelope() {
    let output = forge(&["check", "--manifest", "forge.project.toml", "--json"]);
    assert_exit(&output, 0);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["command"], "check");
    assert_eq!(doc["data"]["files"][0], "main.forge");
    assert_eq!(doc["data"]["files"][1], "states.forge");
}

#[test]
fn forge_config_skill_dirs_are_honoured_without_a_manifest() {
    // The run path's fallback: no manifest, but FORGE_CONFIG declares skill_dirs.
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n\n[skills]\nskill_dirs = [\"skills\"]\n",
    )
    .expect("write config");
    let config = tmp.path().join("forge.config.toml");
    let output = forge_in(
        &project(),
        &["check", "skill_only.forge"],
        &[("FORGE_CONFIG", config.to_str().expect("utf-8 path"))],
    );
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");
}

#[test]
fn manifest_check_reports_undeclared_name_in_a_composed_project() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("helper.forge"),
        "task helper\n  needs name: Text\n  gives Text\n  do\n    give name\n",
    )
    .expect("write helper");
    std::fs::write(
        tmp.path().join("main.forge"),
        "task entry\n  gives Text\n  do\n    x = helper(\"world\")\n    give missing\n",
    )
    .expect("write main");
    std::fs::write(
        tmp.path().join("forge.project.toml"),
        "[project]\nname = \"names\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"helper.forge\"]\n",
    )
    .expect("write manifest");

    let output = forge_in(
        tmp.path(),
        &["check", "--manifest", "forge.project.toml"],
        &[],
    );
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("[E168]") && stderr.contains("undeclared name `missing`"),
        "expected E168 for the missing name: {stderr}"
    );
    assert!(
        stderr.contains("main.forge"),
        "diagnostic must name its source file: {stderr}"
    );
    assert!(
        !stderr.contains("E160"),
        "helper declared in the sibling source must resolve: {stderr}"
    );
}

#[test]
fn manifest_check_not_composed_only_by_boundary_directive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("event.forge"),
        "#! boundary: server\n\nevent Order\n  id: Text\n",
    )
    .expect("write event");
    std::fs::write(
        tmp.path().join("main.forge"),
        "#! boundary: server\n\nagent a\n  on Order\n    say bogus\n",
    )
    .expect("write main");
    std::fs::write(
        tmp.path().join("forge.project.toml"),
        "[project]\nname = \"names\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"event.forge\"]\n",
    )
    .expect("write manifest");

    let output = forge_in(
        tmp.path(),
        &["check", "--manifest", "forge.project.toml"],
        &[],
    );
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("[E168]") && stderr.contains("undeclared name `bogus`"),
        "merged check must see the declared event fields: {stderr}"
    );
}

#[test]
fn manifest_check_sees_emits_in_sibling_sources() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("event.forge"),
        "#! boundary: server\n\nevent Order\n  id: Text\n",
    )
    .expect("write event");
    std::fs::write(
        tmp.path().join("emit.forge"),
        "#! boundary: server\n\nagent b\n  on start\n    emit Order(id: \"1\", note: \"n\")\n",
    )
    .expect("write emit");
    std::fs::write(
        tmp.path().join("main.forge"),
        "#! boundary: server\n\nagent a\n  on Order\n    say note\n",
    )
    .expect("write main");
    std::fs::write(
        tmp.path().join("forge.project.toml"),
        "[project]\nname = \"names\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"event.forge\", \"emit.forge\"]\n",
    )
    .expect("write manifest");

    let output = forge_in(
        tmp.path(),
        &["check", "--manifest", "forge.project.toml"],
        &[],
    );
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");
}

#[test]
fn manifest_cross_state_source_alone_does_not_report_lifecycle_names() {
    let dir = cross_project();
    let output = forge_in(&dir, &["check", "main.forge"], &[]);
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("[E040]") && stderr.contains("unknown lifecycle `GreetingPhase`"),
        "expected the unknown-lifecycle error: {stderr}"
    );
    assert!(
        !stderr.contains("E168"),
        "an undeclared lifecycle must not trigger E168: {stderr}"
    );
    assert!(
        !stderr.contains("did you mean `file`?"),
        "lifecycle names must not be suggested as missing names: {stderr}"
    );
}

#[test]
fn manifest_check_reports_handler_parameter_in_the_agent_source_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("events.forge"), "event Order\n  id: Text\n")
        .expect("write events");
    std::fs::write(
        tmp.path().join("main.forge"),
        "agent a\n  subscribe Order\n  on Order(id: Number)\n    say id\n",
    )
    .expect("write main");
    std::fs::write(
        tmp.path().join("forge.project.toml"),
        "[project]\nname = \"handler-params\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"events.forge\"]\n",
    )
    .expect("write manifest");

    let output = forge_in(
        tmp.path(),
        &["check", "--manifest", "forge.project.toml"],
        &[],
    );
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("[E169]") && stderr.contains("handler `on Order` parameter `id`"),
        "expected E169 for the handler parameter: {stderr}"
    );
    let diagnostic = &stderr[stderr
        .find("[E169]")
        .unwrap_or_else(|| panic!("no E169: {stderr}"))..];
    assert!(
        diagnostic.contains("main.forge") && !diagnostic.contains("events.forge"),
        "diagnostic must name the agent source file: {stderr}"
    );
}

/// Resolver and checker diagnostics share one order (#890): file as given, then
/// position. `forge build` names the file an unknown capability is in.
#[test]
fn resolver_and_checker_diagnostics_share_one_order() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("forge.project.toml"),
        "[project]\nname = \"order\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"b.forge\"\nsources = [\"a.forge\"]\n",
    )
    .unwrap();
    // W041 (line 1) comes from a checker, E010 (line 5) from the resolver.
    std::fs::write(
        dir.join("b.forge"),
        "states B\n  on -> off\n\nuse\n  data.nope\n\nfn main\n  say \"x\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("a.forge"), "use\n  data.none\n").unwrap();

    let order = |args: &[&str]| -> Vec<(String, String)> {
        let output = forge_in(dir, args, &[]);
        assert_exit(&output, 1);
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        doc["data"]["diagnostics"]
            .as_array()
            .unwrap_or_else(|| panic!("no diagnostics array: {doc}"))
            .iter()
            .map(|d| {
                (
                    d["file"].as_str().unwrap().to_string(),
                    d["code"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let expected = [
        ("b.forge", "W041"),
        ("b.forge", "E010"),
        ("a.forge", "E010"),
    ]
    .map(|(file, code)| (file.to_string(), code.to_string()));
    for args in [
        &["check", "--json", "--manifest", "forge.project.toml"][..],
        &["check", "--json", "b.forge", "a.forge"],
        &["check", "--json", "--merge", "b.forge", "a.forge"],
    ] {
        assert_eq!(order(args), expected, "{args:?}");
    }
    assert_eq!(order(&["check", "--json", "b.forge"]), expected[..2]);

    let output = forge_in(
        dir,
        &["build", "--dry-run", "--manifest", "forge.project.toml"],
        &[],
    );
    assert_exit(&output, 1);
    let stderr = stderr_of(&output);
    let places = ["b.forge:1", "b.forge:5", "a.forge:2"].map(|place| stderr.find(place));
    assert!(
        places.iter().all(Option::is_some) && places.is_sorted(),
        "the build must show the same files in the same order: {stderr}"
    );
}
