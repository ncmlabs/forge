// Skill executor propagation through systems, spawned agents and pool workers (#900).
//
// Each path runs the real `forge` binary against a temporary project with two
// fixture skills: a deterministic command skill and a model-run skill. The run
// must execute both, charge the single model call once, and attribute its trace
// frames and run-summary cost to the calling agent.

use std::path::Path;
use std::process::{Command, Output};

const DET_SKILL: &str = r#"---
name: det
description: deterministic fixture skill
timeout: 30
capabilities:
  - name: echo
    inputs: [Text]
    output: Text
    params: [text]
    executor:
      kind: command
      argv: [printf, "%s", "det-{text}"]
---

Deterministic fixture skill body.
"#;

const MODEL_SKILL: &str = r#"---
name: model
description: model fixture skill
timeout: 30
allowed-tools: Read
---

Return the model fixture result.
"#;

const PLACE_SKILL: &str = r#"---
name: place
description: deterministic pwd fixture skill
timeout: 30
capabilities:
  - name: pwd
    inputs: []
    output: Text
    executor:
      kind: command
      argv: [pwd, "-P"]
---

Deterministic pwd fixture skill body.
"#;

const SHELL_BODY: &str = "Run the requested command and return its output.";

const SHELL_SKILL: &str = r#"---
name: shell
description: model bash fixture skill
timeout: 30
allowed-tools: Bash
---

Run the requested command and return its output.
"#;

fn write_config(dir: &Path, budget_usd: Option<f32>) {
    let mut config = String::from("[llm]\ndefault = \"mock\"\n");
    if let Some(budget) = budget_usd {
        config.push_str(&format!("\n[llm.budget]\nmax_cost_usd = {budget}\n"));
    }
    config.push_str(
        r#"
[providers.mock]
type = "mock"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#,
    );
    std::fs::write(dir.join("forge.config.toml"), config).expect("write config");
}

fn write_project(program: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, body) in [
        ("det", DET_SKILL),
        ("model", MODEL_SKILL),
        ("place", PLACE_SKILL),
        ("shell", SHELL_SKILL),
    ] {
        let skill_dir = dir.path().join("skills").join(name);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join("SKILL.md"), body).expect("write skill");
    }
    std::fs::write(
        dir.path().join("forge.project.toml"),
        "[project]\nname = \"skill-executor-fixture\"\nversion = \"0.1.0\"\n\n\
         [build]\nentry = \"main.forge\"\n\n\
         [skills]\ndet = { path = \"skills/det\" }\nmodel = { path = \"skills/model\" }\n\
          place = { path = \"skills/place\" }\nshell = { path = \"skills/shell\" }\n",
    )
    .expect("write manifest");
    std::fs::write(dir.path().join("main.forge"), program).expect("write program");
    write_config(dir.path(), None);
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `isolate worktree` runs `git worktree add` from the forge process's
/// working directory, so the project must be a committed git repository.
fn init_git_repo(dir: &Path) {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "forge-test@example.invalid"]);
    run_git(dir, &["config", "user.name", "forge test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "seed"]);
}

fn run_forge_test(dir: &Path) -> Output {
    let config = dir.join("forge.config.toml");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir)
        .args(["test", "--json", "main.forge"])
        .env("HOME", dir)
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT");
    cmd.output().expect("run forge binary")
}

fn output_lines(doc: &serde_json::Value) -> Vec<&str> {
    doc["data"]["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter_map(|line| line.as_str())
        .collect()
}

/// The fixture call key (`src/llm/fixtures.rs`): provider, system and prompt
/// NUL-separated, then the json-mode byte, a NUL, and the tool names.
fn fixture_key(provider: &str, system: &str, prompt: &str) -> String {
    let mut buf = Vec::new();
    for part in [provider, system, prompt] {
        buf.extend_from_slice(part.as_bytes());
        buf.push(0);
    }
    buf.push(false as u8);
    buf.push(0);
    buf.extend_from_slice(b"bash_exec");
    forge::portability::sha256_hex(&buf)
}

/// Recordings for one `shell.invoke("bash-pwd")` agentic loop: turn 1 asks
/// for `bash_exec` (`touch skill-marker.txt && pwd -P`), turn 2 answers.
/// The second key only matches when `pwd -P` printed `expected_pwd`, so a
/// skill running in the wrong directory misses the replay.
fn write_shell_fixture(dir: &Path, expected_pwd: &str) {
    let system = format!(
        "You are executing a skill. Follow these instructions exactly.\n\n{}\n\n\
         Respond with the final result as plain text when done. \
         Do not wrap the result in markdown code blocks.",
        SHELL_BODY
    );
    let first_prompt = "Execute: invoke\nArguments:\n  _0: bash-pwd";
    let second_prompt = format!(
        "{first_prompt}\n\nTool results from turn 1:\nTool 'bash_exec' result: {expected_pwd}\n"
    );
    let response = |content: &str, tool_calls: serde_json::Value| {
        serde_json::json!({
            "content": content,
            "tool_calls": tool_calls,
            "model_used": "mock-model",
            "provider_name": "mock",
            "confidence": 0.85,
            "origin": "mock",
        })
    };
    let fixture = serde_json::json!({
        "version": 2,
        "calls": [
            {
                "key": fixture_key("mock", &system, first_prompt),
                "index": 0,
                "provider": "mock",
                "prompt_preview": first_prompt,
                "response": response("", serde_json::json!([{
                    "id": "call_1",
                    "name": "bash_exec",
                    "arguments": { "command": "touch skill-marker.txt && pwd -P" }
                }])),
            },
            {
                "key": fixture_key("mock", &system, &second_prompt),
                "index": 0,
                "provider": "mock",
                "prompt_preview": second_prompt,
                "response": response("shell-done", serde_json::json!([])),
            },
        ],
    });
    std::fs::write(
        dir.join("main.forge.fixtures.json"),
        serde_json::to_string_pretty(&fixture).expect("encode fixture"),
    )
    .expect("write fixture");
}

fn run_forge(dir: &Path, trace: bool) -> Output {
    let config = dir.join("forge.config.toml");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir)
        .args(["run", "--json", "--manifest", "forge.project.toml"])
        .env("HOME", dir)
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT");
    if trace {
        cmd.env("FORGE_TRACE", "1");
    }
    cmd.output().expect("run forge binary")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn assert_success(output: &Output) -> serde_json::Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "run failed\nstdout: {}\nstderr: {}",
        stdout_of(output),
        stderr_of(output)
    );
    let stdout = stdout_of(output);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"))
}

fn trace_events(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str(trimmed).ok()
            } else {
                None
            }
        })
        .collect()
}

fn assert_agent_identity(frame: &serde_json::Value, expected_agent: Option<&str>) {
    match expected_agent {
        Some(agent) => {
            assert_eq!(frame["agent"], agent, "frame: {frame}");
            let instance_id = frame["instance_id"]
                .as_str()
                .unwrap_or_else(|| panic!("missing instance_id: {frame}"));
            assert!(
                uuid::Uuid::parse_str(instance_id).is_ok(),
                "instance_id is not a UUID: {frame}"
            );
            assert_eq!(frame["attempt"], 1, "frame: {frame}");
        }
        None => {
            assert!(frame.get("agent").is_none(), "frame: {frame}");
            assert!(frame.get("instance_id").is_none(), "frame: {frame}");
            assert!(frame.get("attempt").is_none(), "frame: {frame}");
        }
    }
}

fn assert_summary_charges_one_call(
    doc: &serde_json::Value,
    response: &serde_json::Value,
    expected_agent: Option<&str>,
) {
    let summary = &doc["data"]["summary"];
    assert_eq!(summary["llm_calls"], 1, "one model skill call: {doc}");
    assert_eq!(
        summary["tokens_in"], response["tokens_in"],
        "run tokens_in must equal the single skill response: {doc}"
    );
    assert_eq!(
        summary["tokens_out"], response["tokens_out"],
        "run tokens_out must equal the single skill response: {doc}"
    );
    let cost = summary["cost_usd"].as_f64().expect("run cost");
    let frame_cost = response["cost_usd"].as_f64().expect("response cost");
    assert!(cost > 0.0, "model skill call must be billed: {doc}");
    assert!(
        (cost - frame_cost).abs() < 1e-6,
        "run cost must equal the single skill response: {doc} vs {response}"
    );
    assert_eq!(
        doc["cost"].as_f64().expect("envelope cost"),
        cost,
        "envelope cost must match summary: {doc}"
    );

    match expected_agent {
        Some(agent) => {
            assert_eq!(
                summary["outside_agent"]["llm_calls"], 0,
                "agent skill call must not be outside_agent: {doc}"
            );
            let rows = summary["by_agent"].as_array().expect("by_agent array");
            let row = rows
                .iter()
                .find(|row| row["agent"] == agent)
                .unwrap_or_else(|| panic!("missing row for agent {agent}: {doc}"));
            assert_eq!(row["llm_calls"], 1, "row: {row}");
            assert_eq!(row["tokens_in"], response["tokens_in"], "row: {row}");
            assert_eq!(row["tokens_out"], response["tokens_out"], "row: {row}");
            let row_cost = row["cost_usd"].as_f64().expect("row cost");
            assert!(
                (row_cost - frame_cost).abs() < 1e-6,
                "agent row cost must equal the single skill response: {row} vs {response}"
            );
        }
        None => {
            let outside = &summary["outside_agent"];
            assert_eq!(outside["llm_calls"], 1, "outside call: {doc}");
            assert_eq!(outside["tokens_in"], response["tokens_in"], "{doc}");
            assert_eq!(outside["tokens_out"], response["tokens_out"], "{doc}");
            let outside_cost = outside["cost_usd"].as_f64().expect("outside cost");
            assert!(
                (outside_cost - frame_cost).abs() < 1e-6,
                "outside cost must equal the single skill response: {doc} vs {response}"
            );
        }
    }
}

fn assert_output_contains(doc: &serde_json::Value, expected_lines: &[&str]) {
    let output = doc["data"]["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter_map(|line| line.as_str())
        .collect::<Vec<_>>();
    for expected in expected_lines {
        assert!(
            output.iter().any(|line| line == expected),
            "missing output line {expected:?} in {output:?}: {doc}"
        );
    }
}

/// Run the program once with tracing and no budget, check the skill call is
/// executed, traced under the calling agent and charged once, then check the
/// budget: 1.5 calls of headroom passes, 0.5 calls fails.
fn assert_skill_path(program: &str, expected_lines: &[&str], expected_agent: Option<&str>) {
    let dir = write_project(program);

    let traced = run_forge(dir.path(), true);
    let doc = assert_success(&traced);
    assert_output_contains(&doc, expected_lines);

    let events = trace_events(&stderr_of(&traced));
    let requests: Vec<_> = events
        .iter()
        .filter(|frame| frame["event"] == "llm_request")
        .collect();
    let responses: Vec<_> = events
        .iter()
        .filter(|frame| frame["event"] == "llm_response")
        .collect();
    assert_eq!(requests.len(), 1, "one model skill request: {events:?}");
    assert_eq!(responses.len(), 1, "one model skill response: {events:?}");
    assert_eq!(
        requests[0]["operation"], "skill",
        "request: {}",
        requests[0]
    );
    assert_eq!(
        responses[0]["operation"], "skill",
        "response: {}",
        responses[0]
    );
    assert_agent_identity(requests[0], expected_agent);
    assert_agent_identity(responses[0], expected_agent);
    assert_summary_charges_one_call(&doc, responses[0], expected_agent);

    let call_cost = responses[0]["cost_usd"].as_f64().expect("call cost") as f32;
    assert!(call_cost > 0.0, "priced mock must charge the skill call");

    write_config(dir.path(), Some(call_cost * 1.5));
    let headroom = run_forge(dir.path(), false);
    let doc = assert_success(&headroom);
    assert_output_contains(&doc, expected_lines);

    write_config(dir.path(), Some(call_cost * 0.5));
    let crossed = run_forge(dir.path(), false);
    assert_eq!(
        crossed.status.code(),
        Some(1),
        "crossing skill budget must fail\nstdout: {}\nstderr: {}",
        stdout_of(&crossed),
        stderr_of(&crossed)
    );
    let combined = format!("{}\n{}", stdout_of(&crossed), stderr_of(&crossed));
    assert!(
        combined.contains("budget exceeded"),
        "budget crossing must be reported: {combined}"
    );
}

#[test]
fn system_agent_skill_calls_use_the_run_skill_executor() {
    let program = r#"use
  skill.det.echo
  skill.model

agent worker
  on start
    d = skill.det.echo("system-det")
    m = skill.model.invoke("system-model")
    say "system:{d}:{m}"

system s
  use
    w: worker
"#;
    assert_skill_path(
        program,
        &["system:det-system-det:mock response"],
        Some("worker"),
    );
}

#[test]
fn spawned_agent_skill_calls_use_the_caller_skill_executor() {
    let program = r#"use
  skill.det.echo
  skill.model

agent child
  on start
    d = skill.det.echo("spawn-det")
    m = skill.model.invoke("spawn-model")
    say "spawn:{d}:{m}"

fn main
  spawn child as "c"
"#;
    assert_skill_path(
        program,
        &["spawn:det-spawn-det:mock response"],
        Some("child"),
    );
}

#[test]
fn pool_task_worker_skill_calls_use_the_caller_skill_executor() {
    let program = r#"use
  skill.det.echo
  skill.model

task pool_task
  do
    d = skill.det.echo("pool-det")
    m = skill.model.invoke("pool-model")
    say "pool-task:{d}:{m}"
    give "pool-done"

pool workers
  workers: pool_task * 1
  strategy: fastest

fn main
  result = workers("run")
  say "pool-result:{result}"
"#;
    assert_skill_path(
        program,
        &[
            "pool-task:det-pool-det:mock response",
            "pool-result:pool-done",
        ],
        None,
    );
}

#[test]
fn pool_fallback_skill_calls_use_the_caller_skill_executor() {
    let program = r#"use
  skill.det.echo
  skill.model

task broken
  do
    x = 1 / 0
    give x

task backup
  do
    d = skill.det.echo("fallback-det")
    m = skill.model.invoke("fallback-model")
    give "fallback:{d}:{m}"

pool workers
  workers: broken * 1
  strategy: fastest
  fallback: backup

fn main
  result = try workers.send("run") or "caught"
  say "fallback-result:{result}"
"#;
    assert_skill_path(
        program,
        &["fallback-result:fallback:det-fallback-det:mock response"],
        None,
    );
}

#[test]
fn pool_agent_worker_skill_calls_use_the_caller_skill_executor() {
    let program = r#"use
  skill.det.echo
  skill.model

agent worker
  on run
    d = skill.det.echo("pool-agent-det")
    m = skill.model.invoke("pool-agent-model")
    give "pool-agent:{d}:{m}"

pool workers
  workers: worker * 1
  strategy: fastest

fn main
  result = workers.send("run")
  say "pool-agent-result:{result}"
"#;
    assert_skill_path(
        program,
        &["pool-agent-result:pool-agent:det-pool-agent-det:mock response"],
        Some("worker"),
    );
}

#[test]
fn nested_pool_task_started_by_spawned_agent_keeps_the_skill_executor_and_identity() {
    let program = r#"use
  skill.det.echo
  skill.model

task pool_task
  do
    d = skill.det.echo("nested-det")
    m = skill.model.invoke("nested-model")
    say "nested-task:{d}:{m}"
    give "nested-done"

pool workers
  workers: pool_task * 1
  strategy: fastest

agent parent
  on start
    result = workers.send("run")
    say "parent:{result}"

fn main
  spawn parent as "p"
"#;
    assert_skill_path(
        program,
        &[
            "nested-task:det-nested-det:mock response",
            "parent:nested-done",
        ],
        Some("parent"),
    );
}

fn isolated_child_program(isolate: bool) -> String {
    let spawn = if isolate {
        "fn main\n  spawn child as \"c\"\n      isolate worktree \"900-skill-worktree\"\n"
    } else {
        "fn main\n  spawn child as \"c\"\n"
    };
    format!(
        "use\n  skill.place.pwd\n  skill.shell\n\n\
         agent child\n  on start\n    p = skill.place.pwd()\n    m = skill.shell.invoke(\"bash-pwd\")\n    say \"child:{{p}}:{{m}}\"\n\n{spawn}"
    )
}

#[test]
fn isolated_child_skills_run_in_the_worktree() {
    let dir = write_project(&isolated_child_program(true));
    init_git_repo(dir.path());
    // `forge test` is a single-file command: it loads skills from the config's
    // `skill_dirs` scan, not from the manifest `forge run --manifest` uses.
    let mut config =
        std::fs::read_to_string(dir.path().join("forge.config.toml")).expect("read config");
    config.push_str("\n[skills]\nskill_dirs = [\"./skills\"]\n");
    std::fs::write(dir.path().join("forge.config.toml"), config).expect("write config");
    let main_dir = std::fs::canonicalize(dir.path()).expect("canonicalize main checkout");
    let worktree = main_dir
        .join(".forge-data/worktrees/900-skill-worktree")
        .to_string_lossy()
        .into_owned();
    write_shell_fixture(dir.path(), &worktree);

    let doc = assert_success(&run_forge_test(dir.path()));
    let lines = output_lines(&doc);
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("child:{worktree}:shell-done"))),
        "deterministic and bash_exec skill results must name the worktree: {lines:?}: {doc}"
    );
    assert!(
        !dir.path().join("skill-marker.txt").exists(),
        "bash_exec must not create its marker in the main checkout"
    );
}

#[test]
fn child_without_isolate_runs_skills_in_the_main_checkout() {
    let dir = write_project(&isolated_child_program(false));
    let main_dir = std::fs::canonicalize(dir.path()).expect("canonicalize main checkout");
    let output = run_forge(dir.path(), false);
    let doc = assert_success(&output);
    let lines = output_lines(&doc);
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("child:{}:mock response", main_dir.display()))),
        "without isolate the deterministic skill must run in the main checkout: {lines:?}: {doc}"
    );
}

#[test]
fn pool_task_started_by_isolated_agent_runs_skills_in_the_worktree() {
    let program = r#"use
  skill.place.pwd

task pool_task
  do
    p = skill.place.pwd()
    say "pool-task:{p}"
    give "pool-done"

pool workers
  workers: pool_task * 1
  strategy: fastest

agent parent
  on start
    result = workers("run")
    say "parent:{result}"

fn main
  spawn parent as "p"
      isolate worktree "900-skill-pool-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let main_dir = std::fs::canonicalize(dir.path()).expect("canonicalize main checkout");
    let worktree = main_dir
        .join(".forge-data/worktrees/900-skill-pool-worktree")
        .to_string_lossy()
        .into_owned();

    let doc = assert_success(&run_forge(dir.path(), false));
    let lines = output_lines(&doc);
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("pool-task:{worktree}"))),
        "pool task skill must run in the worktree: {lines:?}: {doc}"
    );
    assert!(
        lines.contains(&"parent:pool-done"),
        "pool result must reach the isolated agent: {lines:?}: {doc}"
    );
}
