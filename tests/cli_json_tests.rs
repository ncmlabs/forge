// Binary tests for the JSON output envelope, semantic exit codes and
// `--fields` (#475). Each test runs the real `forge` binary so the assertions
// cover the process-level contract: one JSON document on stdout, and the
// documented exit code.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use forge::portability::{build_package, load_package};
use forge::runtime::knowledge_store::KnowledgeStore;

fn forge(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .output()
        .expect("failed to execute forge binary")
}

fn forge_env(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute forge binary")
}

fn forge_env_stdin(args: &[&str], envs: &[(&str, &str)], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .envs(envs.iter().copied())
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

fn parse_stdout(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"))
}

fn assert_exit(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "exit code mismatch; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ── check ───────────────────────────────────────────────────────

#[test]
fn check_json_error_file_reports_code_and_next_step() {
    let output = forge(&["check", "--json", "examples/errors/uncertain_error.forge"]);
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "check");
    assert_eq!(doc["data"]["diagnostics"][0]["code"], "E020");
    assert_eq!(doc["data"]["diagnostics"][0]["severity"], "error");
    assert_eq!(doc["error"]["code"], "E020");
    let steps = doc["next_steps"].as_array().expect("next_steps array");
    assert!(
        steps.iter().any(|s| s
            .as_str()
            .unwrap_or_default()
            .contains("forge explain E020")),
        "next_steps must suggest `forge explain E020`: {steps:?}"
    );
    // line/col come from the span (the `give result` line).
    assert_eq!(doc["data"]["diagnostics"][0]["line"], 9);
    assert!(doc["data"]["diagnostics"][0]["col"].as_u64().unwrap() > 0);
}

#[test]
fn check_explicit_files_without_merge_are_checked_independently() {
    // Two unrelated programs, each with its own `fn main`: without `--merge`
    // every file is checked on its own, so a batch of examples stays OK (#544).
    let files = [
        "examples/basics/hello.forge",
        "examples/basics/structured_config.forge",
    ];
    let output = forge(&["check", files[0], files[1]]);
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");

    // With `--merge` they are one program, and two `fn main` blocks cannot merge.
    let merged = forge(&["check", "--merge", files[0], files[1]]);
    assert_exit(&merged, 1);
    let stderr = String::from_utf8_lossy(&merged.stderr);
    assert!(
        stderr.contains("multiple `fn main` blocks found"),
        "expected the merge error: {stderr}"
    );
}

#[test]
fn check_json_warnings_only_exits_two() {
    // tests/fixtures/warnings_only.forge produces exactly one W041 warning.
    let output = forge(&["check", "--json", "tests/fixtures/warnings_only.forge"]);
    assert_exit(&output, 2);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "warning");
    assert!(doc["error"].is_null(), "warnings are not errors: {doc}");
    assert_eq!(doc["warnings"].as_array().unwrap().len(), 1);
    assert!(doc["warnings"][0].as_str().unwrap().starts_with("W041"));
    let severity = doc["data"]["diagnostics"][0]["severity"].as_str().unwrap();
    assert_eq!(severity, "warning");
}

#[test]
fn check_json_clean_file_exits_zero() {
    let output = forge(&["check", "--json", "examples/basics/hello.forge"]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["diagnostics"].as_array().unwrap().len(), 0);
    assert_eq!(doc["cost"], 0.0);
}

#[test]
fn check_fields_trims_data_to_listed_keys() {
    let output = forge(&[
        "check",
        "--json",
        "--fields",
        "diagnostics",
        "examples/errors/uncertain_error.forge",
    ]);
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    let data = doc["data"].as_object().expect("data object");
    assert_eq!(data.len(), 1, "data should only hold diagnostics: {data:?}");
    assert!(data.contains_key("diagnostics"));
}

#[test]
fn forge_output_env_enables_json_mode() {
    let output = forge_env(
        &["check", "examples/basics/hello.forge"],
        &[("FORGE_OUTPUT", "json")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["command"], "check");
}

// ── human mode stays human ──────────────────────────────────────

#[test]
fn human_mode_output_is_unchanged() {
    let output = forge(&["check", "examples/basics/hello.forge"]);
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");
}

// ── run and trace ───────────────────────────────────────────────

#[test]
fn run_json_keeps_say_output_out_of_stdout() {
    let output = forge_env(
        &["run", "--json", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["command"], "run");
    assert_eq!(doc["data"]["output"], serde_json::json!(["Hello, World!"]));
    assert_eq!(doc["cost"], 0.0);
    assert!(doc["error"].is_null());
}

#[test]
fn run_json_learn_write_failure_is_a_runtime_error_with_the_knowledge_path() {
    let dir = temp_dir("learn-write-error");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let store = blocker.join("ks");
    let store_arg = store.to_string_lossy().replace('\\', "/");
    let program = dir.join("seed.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
    project_id: "pkg-a"
  on start
    learn "lesson" category: "CONTRACT"
    say "seed=ok"
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();

    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );

    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "runtime");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg),
        "error must name the store path '{store_arg}', got: {message}"
    );
    assert!(
        !message.contains("not yet implemented"),
        "a failed write must not be reported as unimplemented: {message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_system_agent_knowledge_write_failure_exits_error() {
    let dir = temp_dir("system-learn-write-error");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let store = blocker.join("ks");
    let store_arg = store.to_string_lossy().replace('\\', "/");
    let program = dir.join("system_seed.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
  on start
    learn "lesson"
    say "seed=ok"

system write_failure_system
  use
    solo: keeper
"#
        ),
    )
    .unwrap();

    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );

    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg),
        "error must name the store path '{store_arg}', got: {message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_human_mode_still_prints_say_output() {
    let output = forge_env(
        &["run", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Hello, World!\n");
}

#[test]
fn run_json_duration_ms_is_wall_clock_time() {
    // #479: the clock used to start inside `emit`, so every envelope reported
    // ~0 ms. A run whose `command` sleeps 200 ms must report at least that.
    let output = forge_env(
        &["run", "--json", "tests/fixtures/slow_command.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let duration = doc["duration_ms"]
        .as_u64()
        .expect("duration_ms is a number");
    assert!(
        duration >= 200,
        "duration_ms must be the command's wall-clock time, got {duration} ms: {doc}"
    );
}

#[test]
fn run_json_reports_parse_and_blocked_runs() {
    let missing = forge(&["run", "--json", "examples/errors/nope.forge"]);
    assert_exit(&missing, 1);
    let doc = parse_stdout(&missing);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "io");

    // FORGE_MOCK keeps config resolution from failing before the static checks
    // run; the run is then blocked by the E020 diagnostic.
    let blocked = forge_env(
        &["run", "--json", "examples/errors/uncertain_error.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&blocked, 1);
    let doc = parse_stdout(&blocked);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "check");
    assert_eq!(doc["data"]["blocked"], true);
    assert_eq!(doc["data"]["diagnostics"][0]["code"], "E020");
}

#[test]
fn trace_json_envelope_names_the_trace_command() {
    let output = forge_env(
        &["trace", "--json", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["command"], "trace");
    assert_eq!(doc["data"]["output"], serde_json::json!(["Hello, World!"]));
}

// ── pool workers (#475) ─────────────────────────────────────────

#[test]
fn run_json_pool_worker_say_lands_in_data_output() {
    // tests/fixtures/pool_say.forge runs two LLM workers that each `say`.
    // `parse_stdout` deserializes the *whole* stdout as one JSON document, so a
    // worker `say` reaching stdout makes this test fail.
    let output = forge_env(
        &["run", "--json", "tests/fixtures/pool_say.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(
        doc["data"]["output"],
        serde_json::json!([
            "worker says mock response",
            "worker says mock response",
            "pool done"
        ])
    );
    assert_eq!(doc["cost"], 0.0);
}

#[test]
fn run_json_spawned_child_say_lands_in_data_output() {
    // tests/fixtures/spawn_child_say.forge prints only from a spawned agent's
    // `on start`; the child shares the parent's buffer, so the line is in
    // `data.output` and stdout stays one JSON document.
    let output = forge_env(
        &["run", "--json", "tests/fixtures/spawn_child_say.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["output"], serde_json::json!(["CHILD-SAYS"]));
    assert_eq!(doc["cost"], 0.0);
}

#[test]
fn run_json_system_agents_say_lands_in_data_output() {
    // tests/fixtures/system_say.forge has no `fn main`: the only output comes
    // from a system's agents (one unsupervised, one warden-managed). Both
    // `say` lines must land in the run record, and stdout stays one JSON
    // document (#550).
    let output = forge_env(
        &["run", "--json", "tests/fixtures/system_say.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    let lines = doc["data"]["output"].as_array().expect("output array");
    assert_eq!(lines.len(), 2, "each agent says exactly once: {doc}");
    assert!(lines.iter().any(|l| l == "LONER-SAYS"), "{doc}");
    assert!(lines.iter().any(|l| l == "GUARDED-SAYS"), "{doc}");
    assert_eq!(doc["cost"], 0.0);
}

#[test]
fn run_system_agents_say_prints_once_without_false_warning() {
    // Human mode: each `say` line appears exactly once on stdout, and the
    // system run no longer claims to have produced nothing observable (#550).
    let output = forge_env(
        &["run", "tests/fixtures/system_say.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches("LONER-SAYS").count(),
        1,
        "unsupervised agent line must print once: {stdout}"
    );
    assert_eq!(
        stdout.matches("GUARDED-SAYS").count(),
        1,
        "warden-managed agent line must print once: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("without any observable output"),
        "false warning fired: {stderr}"
    );
}

#[test]
fn run_json_system_agents_spend_lands_in_cost_and_summary() {
    // Both agents in tests/fixtures/system_say.forge reason on start — one
    // built by the unsupervised path, one by the warden path. Their spend
    // must reach the run's cost tracker and summary (#550).
    let dir = temp_dir("system-cost");
    let config = priced_mock_config(&dir);
    let output = forge_env(
        &["run", "--json", "tests/fixtures/system_say.forge"],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    // Exactly the two agents. `llm_calls` is traced, not billed: it only shows
    // both agents ran.
    assert_eq!(
        summary["llm_calls"].as_u64(),
        Some(2),
        "both system agents' LLM calls must be counted: {doc}"
    );
    // The fixture's two agents spend 3+4 tokens in and 3+3 out. These exact
    // totals are what fail if either spawn path drops the cost tracker (#550).
    assert_eq!(summary["tokens_in"].as_u64(), Some(7), "{doc}");
    assert_eq!(summary["tokens_out"].as_u64(), Some(6), "{doc}");
    assert!(
        doc["cost"].as_f64().unwrap() > 0.0,
        "system agent spend must land in the envelope cost: {doc}"
    );
    assert_eq!(
        summary["cost_usd"].as_f64().unwrap(),
        doc["cost"].as_f64().unwrap(),
        "data.summary.cost_usd must match the envelope cost: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_pool_worker_spend_lands_in_cost() {
    let dir = temp_dir("pool-cost");
    let config = priced_mock_config(&dir);
    let output = forge_env(
        &["run", "--json", "tests/fixtures/pool_say.forge"],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert!(
        doc["cost"].as_f64().unwrap() > 0.0,
        "two billed pool workers must show up in cost: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── end-of-run summary (#479) ───────────────────────────────────

#[test]
fn run_json_summary_counts_calls_tokens_and_matches_cost() {
    let dir = temp_dir("summary-cost");
    let config = priced_mock_config(&dir);
    // pool_say runs two billed LLM workers, so the summary must show calls,
    // tokens and the same USD as the envelope's `cost`.
    let output = forge_env(
        &["run", "--json", "tests/fixtures/pool_say.forge"],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    let calls = summary["llm_calls"].as_u64().expect("llm_calls number");
    // Exactly the two workers: `>= 1` would pass if one worker's call were
    // dropped (#479 review).
    assert_eq!(
        calls, 2,
        "both pool workers' LLM calls must be counted: {doc}"
    );
    assert!(summary["tokens_in"].as_u64().unwrap() > 0, "{doc}");
    assert!(summary["tokens_out"].as_u64().unwrap() > 0, "{doc}");
    assert_eq!(
        summary["cost_usd"].as_f64().unwrap(),
        doc["cost"].as_f64().unwrap(),
        "data.summary.cost_usd must match the envelope cost: {doc}"
    );
    let p50 = summary["confidence"]["p50"].as_f64().expect("p50");
    let min = summary["confidence"]["min"].as_f64().expect("min");
    assert!(min <= p50, "the spread must be a spread: {doc}");
    assert!(summary["duration_ms"].as_u64().unwrap() > 0, "{doc}");
    // JSON mode carries the summary in the envelope, never on stderr.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("LLM call"),
        "JSON mode must not print the human summary line: {stderr:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_summary_of_a_zero_llm_program_is_zero() {
    // examples/basics/hello.forge makes no LLM call at all.
    let output = forge_env(
        &["run", "--json", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    assert_eq!(summary["by_agent"], serde_json::json!([]), "{doc}");
    assert_eq!(summary["llm_calls"], 0);
    assert_eq!(summary["tokens_in"], 0);
    assert_eq!(summary["tokens_out"], 0);
    assert_eq!(summary["cost_usd"], 0.0);
    assert_eq!(summary["warden_events"], 0);
    assert!(
        summary["confidence"].is_null(),
        "no calls → no confidence spread: {doc}"
    );
    let outside = &summary["outside_agent"];
    assert_eq!(outside["llm_calls"], 0, "{doc}");
    assert_eq!(outside["tokens_in"], 0, "{doc}");
    assert_eq!(outside["tokens_out"], 0, "{doc}");
    assert_eq!(outside["cost_usd"], 0.0, "{doc}");
    assert_eq!(outside["warden_events"], 0, "{doc}");
    assert!(outside["confidence"].is_null(), "{doc}");
}

#[test]
fn run_json_summary_zero_llm_agent_has_zero_rows() {
    // A run with an agent but no LLM call keeps the bucket visible with zeroes;
    // outside_agent stays zero and confidence stays null.
    let output = forge_env(
        &["run", "--json", "tests/fixtures/spawn_child_say.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    assert!(summary["confidence"].is_null(), "{doc}");
    let outside = &summary["outside_agent"];
    for key in ["llm_calls", "tokens_in", "tokens_out", "warden_events"] {
        assert_eq!(outside[key], 0, "outside_agent.{key} must be zero: {doc}");
    }
    assert_eq!(outside["cost_usd"], 0.0, "{doc}");
    assert!(outside["confidence"].is_null(), "{doc}");
    let rows = summary["by_agent"]
        .as_array()
        .expect("by_agent must be an array");
    assert_eq!(rows.len(), 1, "one spawned zero-call agent row: {doc}");
    for row in rows {
        for key in ["llm_calls", "tokens_in", "tokens_out", "warden_events"] {
            assert_eq!(row[key], 0, "zero-call agent row.{key}: {doc}");
        }
        assert_eq!(row["cost_usd"], 0.0, "{doc}");
        assert!(row["confidence"].is_null(), "{doc}");
    }
}

#[test]
fn run_json_summary_bills_skill_llm_calls() {
    // A skill's LLM call must be counted AND billed (#479 review): the skill
    // bridge used to emit `llm_response` without touching the cost tracker, so
    // this run read `1 LLM call · 0 tok · $0.000` while the envelope's `cost`
    // was 0.0 too.
    let dir = temp_dir("skill-cost");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        "[llm]\n\
         default = \"mock\"\n\n\
         [providers.mock]\n\
         type = \"mock\"\n\n\
         [providers.mock.capabilities]\n\
         cost_per_1k_input = 1.0\n\
         cost_per_1k_output = 1.0\n\n\
         [skills]\n\
         skill_dirs = [\"tests/fixtures/sentinel/skills\"]\n",
    )
    .expect("write priced skill config");
    let config = config.to_string_lossy().to_string();

    let output = forge_env(
        &["run", "--json", "tests/fixtures/skill_llm.forge"],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    assert!(
        summary["llm_calls"].as_u64().unwrap() >= 1,
        "the skill's LLM call must be counted: {doc}"
    );
    assert!(
        summary["tokens_in"].as_u64().unwrap() > 0,
        "the skill's input tokens must be billed: {doc}"
    );
    assert!(
        summary["tokens_out"].as_u64().unwrap() > 0,
        "the skill's output tokens must be billed: {doc}"
    );
    let cost = summary["cost_usd"].as_f64().expect("skill cost");
    assert!(cost > 0.0, "the skill's cost must be billed: {doc}");
    assert_eq!(
        cost,
        doc["cost"].as_f64().unwrap(),
        "data.summary.cost_usd must match the envelope cost: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_summary_splits_by_agent_and_outside_agent() {
    let dir = temp_dir("summary-by-agent");
    let config = priced_mock_config(&dir);
    let program = dir.join("by_agent.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

agent worker
  on start
    result = reason "agent prompt"
    say result

fn main
  spawn worker as "w"
  outside = reason "outside prompt"
  say outside
"#,
    )
    .expect("write agent + outside program");

    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    let rows = summary["by_agent"].as_array().expect("by_agent array");
    assert_eq!(rows.len(), 1, "one agent incarnation: {doc}");
    let row = &rows[0];
    assert_eq!(row["agent"], "worker", "{doc}");
    assert!(
        uuid::Uuid::parse_str(row["instance_id"].as_str().expect("instance_id")).is_ok(),
        "instance_id must be a UUID string: {doc}"
    );
    assert_eq!(row["attempt"], 1, "{doc}");
    assert!(
        row.get("previous_instance_id").is_none(),
        "the summary omits previous_instance_id: {doc}"
    );
    assert_eq!(row["llm_calls"], 1, "{doc}");
    assert!(row["tokens_in"].as_u64().unwrap() > 0, "{doc}");
    assert!(row["tokens_out"].as_u64().unwrap() > 0, "{doc}");
    assert!(row["cost_usd"].as_f64().unwrap() > 0.0, "{doc}");
    assert!(row["confidence"]["p50"].is_number(), "{doc}");
    assert!(row["confidence"]["min"].is_number(), "{doc}");

    let outside = &summary["outside_agent"];
    assert_eq!(outside["llm_calls"], 1, "{doc}");
    assert!(outside["tokens_in"].as_u64().unwrap() > 0, "{doc}");
    assert!(outside["tokens_out"].as_u64().unwrap() > 0, "{doc}");
    assert!(outside["cost_usd"].as_f64().unwrap() > 0.0, "{doc}");
    assert!(outside["confidence"]["p50"].is_number(), "{doc}");
    assert!(outside["confidence"]["min"].is_number(), "{doc}");
    assert!(outside.get("agent").is_none(), "{doc}");
    assert!(outside.get("instance_id").is_none(), "{doc}");
    assert!(outside.get("attempt").is_none(), "{doc}");

    // Fold the rows in published order, then outside_agent: every integer
    // total must match exactly and cost must reproduce the same f64 sum.
    let mut llm_calls = 0u64;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut warden_events = 0u64;
    let mut cost_usd = 0.0f64;
    for row in rows.iter().chain(std::iter::once(outside)) {
        llm_calls += row["llm_calls"].as_u64().unwrap();
        tokens_in += row["tokens_in"].as_u64().unwrap();
        tokens_out += row["tokens_out"].as_u64().unwrap();
        warden_events += row["warden_events"].as_u64().unwrap();
        let row_cost = row["cost_usd"].as_f64().unwrap();
        assert!(row_cost >= 0.0, "cost_usd must be non-negative: {row}");
        cost_usd += row_cost;
    }
    assert_eq!(summary["llm_calls"].as_u64(), Some(llm_calls), "{doc}");
    assert_eq!(summary["tokens_in"].as_u64(), Some(tokens_in), "{doc}");
    assert_eq!(summary["tokens_out"].as_u64(), Some(tokens_out), "{doc}");
    assert_eq!(
        summary["warden_events"].as_u64(),
        Some(warden_events),
        "{doc}"
    );
    assert_eq!(
        summary["cost_usd"].as_f64().unwrap(),
        cost_usd,
        "summary cost must equal the row-order f64 fold exactly: {doc}"
    );
    assert_eq!(
        summary["cost_usd"].as_f64().unwrap(),
        doc["cost"].as_f64().unwrap(),
        "the envelope cost stays summary.cost_usd: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_json_replay_summary_is_zero_spend_and_pools_confidence() {
    let dir = temp_dir("replay-summary");
    let config = priced_mock_config(&dir);
    let program = dir.join("replay_summary.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

agent worker
  on start
    first = reason "worker first prompt"
    second = reason "worker second prompt"
    say first
    say second

fn main
  spawn worker as "w"
  outside = reason "outside prompt"
  say outside
"#,
    )
    .expect("write replay program");
    let fixtures = dir.join("replay_summary.fixtures.json");
    let fixtures_arg = fixtures.to_string_lossy().to_string();

    let recorded = forge_env(
        &[
            "run",
            "--json",
            program.to_str().unwrap(),
            "--record",
            &fixtures_arg,
        ],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&recorded, 0);

    // Give the worker two low-confidence samples and the outside call one
    // high-confidence sample. The pooled median (0.69) differs from the median
    // of the per-agent medians ((0.69 + 0.85) / 2 = 0.77). Drop the stored
    // confidence fields (#814) so this exercises the old-recording estimate
    // from the content instead of the recorded mock confidence. A fresh
    // recording is version 2, so downgrade it to simulate an old recording.
    let mut fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&fixtures).expect("read fixture"))
            .expect("parse fixture");
    let calls = fixture["calls"].as_array_mut().expect("fixture calls");
    assert_eq!(calls.len(), 3, "worker x2 + outside x1: {fixture}");
    for call in calls {
        let preview = call["prompt_preview"].as_str().unwrap_or_default();
        let content = if preview.contains("worker") {
            "i think unclear"
        } else {
            "certain"
        };
        call["response"]["content"] = serde_json::json!(content);
        let response = call["response"].as_object_mut().expect("response object");
        response.remove("confidence");
        response.remove("origin");
        response.remove("confidence_reason");
    }
    fixture["version"] = serde_json::json!(1);
    std::fs::write(&fixtures, serde_json::to_string_pretty(&fixture).unwrap())
        .expect("write mutated fixture");

    let output = forge_env(
        &[
            "test",
            "--json",
            program.to_str().unwrap(),
            "--fixtures",
            &fixtures_arg,
        ],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    let summary = &doc["data"]["summary"];
    let rows = summary["by_agent"].as_array().expect("by_agent array");
    assert_eq!(rows.len(), 1, "one agent row: {doc}");
    let worker = &rows[0];
    assert_eq!(worker["agent"], "worker", "{doc}");
    assert_eq!(worker["llm_calls"], 2, "{doc}");
    assert_eq!(summary["outside_agent"]["llm_calls"], 1, "{doc}");
    assert_eq!(summary["llm_calls"], 3, "{doc}");

    // Replay spends nothing in the totals, in every printed row, and outside.
    for row in rows
        .iter()
        .chain(std::iter::once(&summary["outside_agent"]))
    {
        assert_eq!(row["tokens_in"], 0, "replay must report zero tokens: {row}");
        assert_eq!(
            row["tokens_out"], 0,
            "replay must report zero tokens: {row}"
        );
        assert_eq!(row["cost_usd"], 0.0, "replay must spend zero: {row}");
        assert!(row["cost_usd"].as_f64().unwrap() >= 0.0, "{row}");
    }
    assert_eq!(summary["tokens_in"], 0, "{doc}");
    assert_eq!(summary["tokens_out"], 0, "{doc}");
    assert_eq!(summary["cost_usd"], 0.0, "{doc}");
    assert_eq!(doc["cost"], 0.0, "{doc}");

    let worker_p50 = worker["confidence"]["p50"].as_f64().expect("worker p50");
    let outside_p50 = summary["outside_agent"]["confidence"]["p50"]
        .as_f64()
        .expect("outside p50");
    let pooled_p50 = summary["confidence"]["p50"].as_f64().expect("run p50");
    let median_of_medians = (worker_p50 + outside_p50) / 2.0;
    assert!(
        worker_p50 < outside_p50,
        "fixture must separate row confidences: {doc}"
    );
    assert!(
        (pooled_p50 - worker_p50).abs() < 1e-6,
        "run confidence must be the pooled median ({worker_p50}), not {pooled_p50}: {doc}"
    );
    assert!(
        (pooled_p50 - median_of_medians).abs() > 0.01,
        "test must distinguish pooled median {pooled_p50} from median-of-medians {median_of_medians}: {doc}"
    );
    assert_eq!(
        summary["confidence"]["min"].as_f64(),
        Some(worker_p50),
        "run min is the pooled minimum: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trace_json_carries_the_summary_too() {
    let output = forge_env(
        &["trace", "--json", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["command"], "trace");
    assert_eq!(doc["data"]["summary"]["llm_calls"], 0);
}

#[test]
fn run_human_mode_prints_one_summary_line_on_stderr() {
    // The summary goes to stderr so it never mixes with the program's output;
    // `say` stays the only thing on stdout.
    let output = forge_env(
        &["run", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Hello, World!\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "exactly one summary line and no trace events: {stderr:?}"
    );
    assert!(
        lines[0].starts_with("0 LLM calls · 0 tok · $0.000 · "),
        "zero-LLM programs show zero calls and cost: {stderr:?}"
    );
    assert!(
        lines[0].ends_with('s'),
        "the line ends in a duration: {stderr:?}"
    );
}

#[test]
fn run_quiet_log_level_suppresses_the_human_summary() {
    let output = forge_env(
        &["run", "examples/basics/hello.forge"],
        &[("FORGE_MOCK", "1"), ("FORGE_LOG_LEVEL", "quiet")],
    );
    assert_exit(&output, 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("LLM call"),
        "FORGE_LOG_LEVEL=quiet must silence the summary: {stderr:?}"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Hello, World!\n");
}

// ── config errors (#509) ────────────────────────────────────────

/// Write a config whose `[llm.routing]` table is exactly `routing_body` and
/// return its path, so a routing failure survives all the way to the CLI.
fn routing_config(label: &str, routing_body: &str) -> String {
    let dir = temp_dir(label);
    let path = dir.join("forge.config.toml");
    std::fs::write(
        &path,
        format!(
            "[llm]\ndefault = \"mock\"\n\n[llm.routing]\n{routing_body}\n\n[providers.mock]\ntype = \"mock\"\n"
        ),
    )
    .expect("write config with an invalid [llm.routing]");
    path.to_string_lossy().to_string()
}

/// Run a real program under a broken `[llm.routing]` and return the envelope,
/// asserting the process-level contract: exit 1 and `error.type == "config"`.
fn config_error_doc(label: &str, routing_body: &str) -> serde_json::Value {
    let config = routing_config(label, routing_body);
    let output = forge_env(
        &["run", "--json", "tests/fixtures/replay_llm.forge"],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "config", "{doc}");
    doc
}

#[test]
fn run_json_types_wrong_routing_value_as_config() {
    let doc = config_error_doc("routing-type", "plan = 7");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("llm.routing"), "{message}");
    assert!(message.contains("phase 'plan'"), "{message}");
    assert!(
        message.contains("must be a provider name or a list of provider names (got integer)"),
        "{message}"
    );
}

#[test]
fn run_json_types_unknown_routing_provider_as_config() {
    let doc = config_error_doc("routing-unknown", "plan = [\"mock\", \"ghost\"]");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    // A config typo, not an outage: the old text was "provider … is unavailable".
    assert!(message.contains("invalid [llm] configuration"), "{message}");
    assert!(!message.contains("is unavailable"), "{message}");
    assert!(message.contains("phase 'plan'"), "{message}");
    assert!(message.contains("unknown provider 'ghost'"), "{message}");
}

// ── test (record / replay, #478) ────────────────────────────────

#[test]
fn test_json_replays_recorded_fixtures() {
    let dir = temp_dir("test-replay");
    let fixtures = dir.join("llm.fixtures.json");
    let fixtures_arg = fixtures.to_string_lossy().to_string();

    // Record once on the mock provider (the fixture file is the only artifact).
    let recorded = forge_env(
        &[
            "run",
            "--json",
            "tests/fixtures/replay_llm.forge",
            "--record",
            &fixtures_arg,
        ],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&recorded, 0);
    assert!(fixtures.exists(), "recording must write {}", fixtures_arg);

    let replayed = forge_env(
        &[
            "test",
            "--json",
            "tests/fixtures/replay_llm.forge",
            "--fixtures",
            &fixtures_arg,
        ],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&replayed, 0);
    let doc = parse_stdout(&replayed);
    assert_eq!(doc["command"], "test");
    assert_eq!(doc["data"]["output"], serde_json::json!(["mock response"]));
    assert_eq!(doc["cost"], 0.0);

    // --expect compares the replayed stdout against a file.
    let expect = dir.join("expected.txt");
    std::fs::write(&expect, "mock response\n").unwrap();
    let matched = forge_env(
        &[
            "test",
            "--json",
            "tests/fixtures/replay_llm.forge",
            "--fixtures",
            &fixtures_arg,
            "--expect",
            expect.to_str().unwrap(),
        ],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&matched, 0);
    let doc = parse_stdout(&matched);
    assert_eq!(doc["data"]["matched"], true);

    std::fs::write(&expect, "something else\n").unwrap();
    let mismatched = forge_env(
        &[
            "test",
            "--json",
            "tests/fixtures/replay_llm.forge",
            "--fixtures",
            &fixtures_arg,
            "--expect",
            expect.to_str().unwrap(),
        ],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&mismatched, 1);
    let doc = parse_stdout(&mismatched);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["data"]["matched"], false);
    assert_eq!(doc["error"]["type"], "runtime");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_json_without_fixtures_exits_one() {
    let output = forge_env(
        &["test", "--json", "tests/fixtures/echo_agent.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "io");
    assert!(doc["error"]["suggestion"]
        .as_str()
        .unwrap()
        .contains("--record"));
}

// ── cost, build, export/import/inspect ──────────────────────────

#[test]
fn cost_json_estimates_without_llm_calls() {
    // A checking-clean program with one `reason` operation: the faulty
    // `examples/errors/uncertain_error.forge` no longer estimates, because
    // `cost` now blocks on errors (#815).
    let dir = temp_dir("cost-without-llm");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write cost program");
    let output = forge(&["cost", "--json", program.to_str().unwrap()]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["operations"][0]["kind"], "reason");
    assert!(doc["data"]["estimated_cost_usd"].as_f64().unwrap() > 0.0);
}

// ── run --dry-run (#477) ────────────────────────────────────────

/// One `reason` operation and one `command` effect, checking clean.
const DRY_RUN_PROGRAM: &str = r#"task plan
  gives Text
  do
    draft = reason "plan the work"
    when draft.sure -> give draft
    else -> give "uncertain"

task run_it
  gives Text
  do
    result = command "echo hi"
    if result.success
      give result.stdout
    else
      give "command failed"

fn main
  say plan()
  say run_it()
"#;

/// The same shape, but the command writes `marker` — so a dry run that
/// executed it can be detected.
fn touch_program(marker: &std::path::Path) -> String {
    format!(
        r#"task run_it
  gives Text
  do
    result = command "touch {}"
    if result.success
      give result.stdout
    else
      give "command failed"

fn main
  say run_it()
"#,
        template_escape(marker)
    )
}

/// A path as a FORGE template string: Windows separators are backslashes, and
/// `\\`, `\"`, `\{`, `\}` are the only escapes the parser accepts in a template.
fn template_escape(path: &std::path::Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('{', "\\{")
        .replace('}', "\\}")
}

/// A config whose only provider points at a closed port: a dry run that built
/// a provider (or called one) would fail instead of exiting 0.
fn unreachable_provider_config(dir: &std::path::Path) -> String {
    let path = dir.join("forge.config.toml");
    std::fs::write(
        &path,
        "[llm]\n\
         default = \"unreachable\"\n\n\
         [providers.unreachable]\n\
         type = \"openai-compat\"\n\
         model = \"test-model\"\n\
         api_key = \"test-key\"\n\
         base_url = \"http://127.0.0.1:9\"\n",
    )
    .expect("write unreachable provider config");
    path.to_string_lossy().to_string()
}

#[test]
fn run_dry_run_json_lists_operations_and_effects() {
    let dir = temp_dir("dry-run-json");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write dry-run program");

    let output = forge(&["run", "--dry-run", "--json", program.to_str().unwrap()]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["command"], "run");
    assert_eq!(doc["data"]["dry_run"], true);
    let operations = doc["data"]["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 1, "one LLM operation expected: {doc}");
    assert_eq!(operations[0]["kind"], "reason");
    let effects = doc["data"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "one effect expected: {doc}");
    assert_eq!(effects[0]["kind"], "command");
    assert_eq!(effects[0]["location"], "task run_it");
    // A dry run executes nothing, so the envelope's `cost` (USD spent) is 0.0
    // and the plan estimate stays in `data` (#528).
    assert_eq!(doc["cost"], 0.0);
    assert!(doc["data"]["estimated_cost_usd"].as_f64().unwrap() > 0.0);
}

#[test]
fn dry_run_and_cost_envelopes_report_zero_spend() {
    let dir = temp_dir("dry-run-zero-cost");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write dry-run program");

    let cases: [&[&str]; 2] = [&["run", "--dry-run", "--json"], &["cost", "--json"]];
    for args in cases {
        let mut argv = args.to_vec();
        argv.push(program.to_str().unwrap());
        let output = forge(&argv);
        assert_exit(&output, 0);
        let doc = parse_stdout(&output);
        assert_eq!(
            doc["cost"], 0.0,
            "`forge {}` spends nothing, so `cost` must be 0.0: {doc}",
            args[0]
        );
        assert!(
            doc["data"]["estimated_cost_usd"].as_f64().unwrap() > 0.0,
            "the estimate must stay in `data.estimated_cost_usd`: {doc}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_dry_run_never_builds_a_provider() {
    let dir = temp_dir("dry-run-provider");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write dry-run program");
    let config = unreachable_provider_config(&dir);

    let output = forge_env(
        &["run", "--dry-run", program.to_str().unwrap()],
        &[("FORGE_CONFIG", &config)],
    );
    assert_exit(&output, 0);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Effects:"),
        "the plan must be printed: {stdout}"
    );
    assert!(
        stdout.contains("nothing was executed"),
        "the plan must say nothing ran: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("falling back"),
        "the unreachable provider config must load, not fall back to mock: {stderr}"
    );
}

#[test]
fn run_dry_run_never_constructs_a_provider() {
    let dir = temp_dir("dry-run-construction");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write dry-run program");
    // A provider type the factory rejects: if the dry-run path ever built the
    // registry — the closest thing to the issue's "provider that panics" — this
    // command would fail instead of printing the plan.
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        "[llm]\n\
         default = \"unbuildable\"\n\n\
         [providers.unbuildable]\n\
         type = \"no-such-provider-type\"\n",
    )
    .expect("write unbuildable provider config");

    let output = forge_env(
        &["run", "--dry-run", program.to_str().unwrap()],
        &[("FORGE_CONFIG", config.to_str().unwrap())],
    );
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("nothing was executed"));
}

#[test]
fn run_dry_run_spawns_no_process() {
    let dir = temp_dir("dry-run-touch");
    let marker = dir.join("ran");
    let program = dir.join("touch.forge");
    std::fs::write(&program, touch_program(&marker)).expect("write touch program");

    let output = forge(&["run", "--dry-run", program.to_str().unwrap()]);
    assert_exit(&output, 0);
    assert!(
        !marker.exists(),
        "a dry run must not execute the command: {}",
        marker.display()
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("nothing was executed"));
}

/// Warnings only (W080: a spawned agent with no failure policy), so the plan is
/// still printed — at `forge check`'s warnings-only exit code 2.
const WARNINGS_PROGRAM: &str = r#"agent specialist
  on start
    say "specialist up"

agent foreman
  on dispatch(topic: Text)
    child = spawn specialist as "spec_{topic}"
    say "spawned {child}"

task plan
  gives Text
  do
    draft = reason "plan the work"
    when draft.sure -> give draft
    else -> give "uncertain"

fn main
  say plan()
"#;

#[test]
fn run_dry_run_json_prints_the_plan_at_warnings_only() {
    let dir = temp_dir("dry-run-warning");
    let program = dir.join("warn.forge");
    std::fs::write(&program, WARNINGS_PROGRAM).expect("write warnings program");

    let output = forge(&["run", "--dry-run", "--json", program.to_str().unwrap()]);
    assert_exit(&output, 2);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "warning");
    assert_eq!(doc["data"]["dry_run"], true);
    assert_eq!(doc["data"]["operations"][0]["kind"], "reason");
    assert_eq!(doc["data"]["effects"][0]["kind"], "spawn");
    assert!(
        doc["warnings"][0].as_str().unwrap().starts_with("W080"),
        "the W080 warning must be listed in the envelope: {doc}"
    );
}

#[test]
fn run_warnings_only_runs_and_reports_the_warning() {
    // #547: W080 must not block the run. `forge check` reports this program as
    // warnings-only (exit 2); `forge run` executes it and exits with the run's
    // own status, listing the warning in the envelope.
    let dir = temp_dir("run-warning");
    let program = dir.join("warn.forge");
    std::fs::write(&program, WARNINGS_PROGRAM).expect("write warnings program");
    let path = program.to_str().unwrap();

    let human = forge_env(&["run", path], &[("FORGE_MOCK", "1")]);
    assert_exit(&human, 0);
    assert!(
        !String::from_utf8_lossy(&human.stdout).is_empty(),
        "a warnings-only program must run: {}",
        String::from_utf8_lossy(&human.stderr)
    );

    let json = forge_env(&["run", "--json", path], &[("FORGE_MOCK", "1")]);
    assert_exit(&json, 0);
    let doc = parse_stdout(&json);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["blocked"], serde_json::Value::Null);
    assert!(
        !doc["data"]["output"].as_array().unwrap().is_empty(),
        "the run's output must be present: {doc}"
    );
    assert!(
        doc["warnings"][0].as_str().unwrap().starts_with("W080"),
        "the W080 warning must be listed in the run envelope: {doc}"
    );
}

#[test]
fn run_human_mode_says_when_the_run_is_blocked() {
    // #547: an error still blocks, and human mode says so after the diagnostics.
    let output = forge_env(
        &["run", "examples/errors/uncertain_error.forge"],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("run blocked: 1 error(s); nothing was executed"),
        "a blocked run must say so on stderr: {stderr}"
    );
}

#[test]
fn cost_json_keeps_every_field_and_adds_effects() {
    // As above: a checking-clean program, not the faulty error example (#815).
    let dir = temp_dir("cost-fields");
    let program = dir.join("plan.forge");
    std::fs::write(&program, DRY_RUN_PROGRAM).expect("write cost program");
    let output = forge(&["cost", "--json", program.to_str().unwrap()]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["command"], "cost");
    let data = doc["data"].as_object().expect("cost data is an object");
    for key in [
        "file",
        "operations",
        "effects",
        "total_tokens_in",
        "total_tokens_out",
        "estimated_cost_usd",
    ] {
        assert!(data.contains_key(key), "cost --json lost `{key}`: {doc}");
    }
    let operation = doc["data"]["operations"][0]
        .as_object()
        .expect("cost operation is an object");
    for key in [
        "kind",
        "location",
        "estimated_tokens_in",
        "estimated_tokens_out",
        "estimated_cost_usd",
    ] {
        assert!(
            operation.contains_key(key),
            "cost operation lost `{key}`: {doc}"
        );
    }
    assert!(
        data.get("dry_run").is_none(),
        "`cost` is not a dry run: {doc}"
    );
}

#[test]
fn run_dry_run_blocks_on_errors_and_refuses_manifest() {
    let blocked = forge(&[
        "run",
        "--dry-run",
        "--json",
        "examples/errors/uncertain_error.forge",
    ]);
    assert_exit(&blocked, 1);
    let doc = parse_stdout(&blocked);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "check");
    assert_eq!(doc["data"]["dry_run"], true);

    let manifest = forge(&["run", "--dry-run", "--manifest", "forge.project.toml"]);
    assert_exit(&manifest, 1);
    assert!(
        String::from_utf8_lossy(&manifest.stderr)
            .contains("--manifest is not supported with --dry-run"),
        "stderr: {}",
        String::from_utf8_lossy(&manifest.stderr)
    );

    // --record needs a provider, so the command line itself is invalid.
    let record = forge(&[
        "run",
        "--dry-run",
        "examples/basics/hello.forge",
        "--record",
    ]);
    assert_exit(&record, 1);
}

#[test]
fn build_json_dry_run_validates() {
    let output = forge(&[
        "build",
        "--json",
        "--dry-run",
        "examples/basics/hello.forge",
    ]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["dry_run"], true);
    assert_eq!(doc["data"]["built"], false);
}

#[test]
fn package_round_trip_json() {
    let dir = temp_dir("pkg");
    let pkg = dir.join("agent.forgepkg.json");
    let store = dir.join("store");
    let pkg_arg = pkg.to_string_lossy().to_string();
    let store_arg = store.to_string_lossy().to_string();

    let exported = forge(&[
        "export",
        "--json",
        "tests/fixtures/echo_agent.forge",
        "--output",
        &pkg_arg,
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["command"], "export");
    assert!(pkg.exists(), "export must write the package file");

    let inspected = forge(&["inspect", "--json", &pkg_arg]);
    assert_exit(&inspected, 0);
    let doc = parse_stdout(&inspected);
    assert_eq!(doc["status"], "success");
    assert!(doc["data"]["inspection"]
        .as_str()
        .unwrap()
        .contains("FORGE Package"));

    let imported = forge(&["import", "--json", &pkg_arg, "--into", &store_arg]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 0);
    assert_eq!(doc["data"]["into"], store_arg);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Run a real agent against `store` with optional `project_id`, returning its
/// `say` lines from `forge run --json`. `handler` is inserted under `on start`.
fn run_knowledge_agent(
    dir: &std::path::Path,
    label: &str,
    store: &std::path::Path,
    project_id: Option<&str>,
    handler: &str,
) -> Vec<String> {
    let store_slash = store.to_string_lossy().replace('\\', "/");
    let scope = project_id
        .map(|id| format!("    project_id: \"{id}\"\n"))
        .unwrap_or_default();
    let program = dir.join(format!("{label}.forge"));
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_slash}"
{scope}  on start
{handler}
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();
    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    doc["data"]["output"]
        .as_array()
        .expect("run output array")
        .iter()
        .map(|line| line.as_str().expect("say line").to_string())
        .collect()
}

fn seed_knowledge(
    dir: &std::path::Path,
    label: &str,
    store: &std::path::Path,
    project_id: Option<&str>,
    fact: &str,
) -> std::path::PathBuf {
    let handler = format!("    learn \"{fact}\" category: \"FACT\"");
    let lines = run_knowledge_agent(dir, label, store, project_id, &handler);
    assert!(lines.is_empty(), "seeding must not print: {lines:?}");
    dir.join(format!("{label}.forge"))
}

fn recall_knowledge(
    dir: &std::path::Path,
    label: &str,
    store: &std::path::Path,
    project_id: Option<&str>,
    fact: &str,
) -> Vec<String> {
    let handler = format!(
        "    prior = recall \"{fact}\"\n    when prior.sure -> say \"SURE:{{prior}}\"\n    when prior.unsure -> say \"UNSURE:{{prior}}\"\n    else -> say \"MISSING\""
    );
    run_knowledge_agent(dir, label, store, project_id, &handler)
}

fn export_agent_package(
    dir: &std::path::Path,
    program: &std::path::Path,
    label: &str,
) -> std::path::PathBuf {
    let pkg = dir.join(format!("{label}.forgepkg.json"));
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["command"], "export");
    pkg
}

fn duplicate_package_entry(pkg: &std::path::Path, out: &std::path::Path) {
    let loaded = load_package(&std::fs::read_to_string(pkg).unwrap()).unwrap();
    let mut knowledge = loaded.knowledge.clone();
    knowledge.push(knowledge[0].clone());
    let rebuilt = build_package(
        &loaded.metadata.agent_name,
        &loaded.metadata.agent_id,
        loaded.metadata.description.clone(),
        loaded.schema.clone(),
        knowledge,
    );
    std::fs::write(out, serde_json::to_string_pretty(&rebuilt).unwrap()).unwrap();
}

#[test]
fn import_without_project_id_into_unscoped_store_is_recallable() {
    let dir = temp_dir("import-scoped-to-unscoped");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-714-UNSCOPED";
    let program = seed_knowledge(&dir, "seed-scoped", &source_store, Some("repo-a"), fact);
    let pkg = export_agent_package(&dir, &program, "scoped-pkg");

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);
    assert!(
        doc["data"]["project_id"].is_null(),
        "unscoped import must report project_id null: {doc}"
    );

    let recalled = recall_knowledge(&dir, "recall-unscoped", &target_store, None, fact);
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "unscoped agent must recall the imported entry as unsure: {recalled:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_with_project_id_scopes_entries_for_recall() {
    let dir = temp_dir("import-project-id-scope");
    let source_store = dir.join("source");
    let target_store = dir.join("shared");
    let fact = "IMPORTED-FACT-714-REPO-B";
    let program = seed_knowledge(&dir, "seed-scoped", &source_store, Some("repo-a"), fact);
    let pkg = export_agent_package(&dir, &program, "scoped-pkg");

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
        "--project-id",
        "repo-b",
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);
    assert_eq!(doc["data"]["project_id"], "repo-b");

    let recalled_b = recall_knowledge(&dir, "recall-repo-b", &target_store, Some("repo-b"), fact);
    assert!(
        recalled_b
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "repo-b must recall the imported entry as unsure: {recalled_b:?}"
    );

    let recalled_c = recall_knowledge(&dir, "recall-repo-c", &target_store, Some("repo-c"), fact);
    assert!(
        recalled_c.iter().all(|line| !line.contains(fact)),
        "repo-c on the same root must not recall repo-b's entry: {recalled_c:?}"
    );
    assert!(
        recalled_c.iter().any(|line| line == "MISSING"),
        "repo-c recall must be empty: {recalled_c:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_with_owner_name_project_id_scopes_entries_for_recall() {
    let dir = temp_dir("import-owner-name-scope");
    let source_store = dir.join("source");
    let target_store = dir.join("shared");
    let fact = "IMPORTED-FACT-714-OWNER-NAME";
    let program = seed_knowledge(&dir, "seed-scoped", &source_store, Some("repo-a"), fact);
    let pkg = export_agent_package(&dir, &program, "scoped-pkg");

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
        "--project-id",
        "owner/name",
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);
    assert_eq!(doc["data"]["project_id"], "owner/name");

    let recalled = recall_knowledge(
        &dir,
        "recall-owner-name",
        &target_store,
        Some("owner/name"),
        fact,
    );
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "owner/name must recall the imported entry as unsure: {recalled:?}"
    );

    let other = recall_knowledge(
        &dir,
        "recall-owner-other",
        &target_store,
        Some("owner/other"),
        fact,
    );
    assert!(
        other.iter().all(|line| !line.contains(fact)),
        "owner/other on the same root must not recall owner/name's entry: {other:?}"
    );
    assert!(
        other.iter().any(|line| line == "MISSING"),
        "owner/other recall must be empty: {other:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_accepts_scope_with_normal_punctuation_and_recalls_it() {
    let dir = temp_dir("import-normal-scope");
    let source_store = dir.join("source");
    let target_store = dir.join("shared");
    let scope = "my-repo_1.x/name";
    let fact = "IMPORTED-FACT-714-NORMAL-SCOPE";
    let program = seed_knowledge(&dir, "seed-scoped", &source_store, Some("repo-a"), fact);
    let pkg = export_agent_package(&dir, &program, "scoped-pkg");

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
        "--project-id",
        scope,
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);
    assert_eq!(doc["data"]["project_id"], scope);

    let recalled = recall_knowledge(
        &dir,
        "recall-normal-scope",
        &target_store,
        Some(scope),
        fact,
    );
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "{scope} must recall the imported entry as unsure: {recalled:?}"
    );

    let human_store = dir.join("human");
    let human = forge(&[
        "import",
        pkg.to_str().unwrap(),
        "--into",
        human_store.to_str().unwrap(),
        "--project-id",
        scope,
    ]);
    assert_exit(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(&format!("for project '{scope}'")),
        "human success line must name the scope: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_rejects_invalid_project_ids_before_writing() {
    let dir = temp_dir("import-invalid-project-id");
    let source_store = dir.join("source");
    let program = seed_knowledge(
        &dir,
        "seed-scoped",
        &source_store,
        Some("repo-a"),
        "IMPORTED-FACT-714-INVALID",
    );
    let pkg = export_agent_package(&dir, &program, "scoped-pkg");
    let abs_scope = dir.join("absolute-scope");
    let abs_arg = abs_scope.to_string_lossy().to_string();

    let cases: Vec<(String, Option<std::path::PathBuf>)> = vec![
        ("../x".to_string(), Some(dir.join("x"))),
        (abs_arg, Some(abs_scope)),
        (String::new(), None),
        ("C:repo".to_string(), None),
        ("C:/repo".to_string(), None),
        ("a\\b".to_string(), None),
        ("..\\x".to_string(), Some(dir.join("x"))),
        ("a ".to_string(), None),
        (" ".to_string(), None),
        ("a{b}".to_string(), None),
        ("a\"b".to_string(), None),
        ("a\nb".to_string(), None),
    ];

    for (index, (project_id, forbidden)) in cases.into_iter().enumerate() {
        let into = dir.join(format!("target-{index}"));
        let imported = forge(&[
            "import",
            "--json",
            pkg.to_str().unwrap(),
            "--into",
            into.to_str().unwrap(),
            "--project-id",
            &project_id,
        ]);
        assert_exit(&imported, 1);
        let doc = parse_stdout(&imported);
        assert_eq!(doc["status"], "error");
        assert!(
            doc["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("invalid --project-id"),
            "error must name the invalid flag: {doc}"
        );
        assert!(
            !into.exists(),
            "invalid --project-id {project_id:?} must not create {}",
            into.display()
        );
        if let Some(forbidden) = forbidden {
            assert!(
                !forbidden.exists(),
                "invalid --project-id {project_id:?} must not create {}",
                forbidden.display()
            );
        }
    }

    // The id is checked before the package is read.
    let missing_pkg = dir.join("missing.forgepkg.json");
    let into = dir.join("target-missing-pkg");
    let rejected = forge(&[
        "import",
        "--json",
        missing_pkg.to_str().unwrap(),
        "--into",
        into.to_str().unwrap(),
        "--project-id",
        "../x",
    ]);
    assert_exit(&rejected, 1);
    let doc = parse_stdout(&rejected);
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("invalid --project-id"),
        "project id validation must run before reading the package: {doc}"
    );
    assert!(!into.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_keeps_existing_entries_beyond_the_default_cap() {
    let dir = temp_dir("import-preserves-cap");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-714-OVER-CAP";
    let program = seed_knowledge(&dir, "seed-unscoped", &source_store, None, fact);
    let pkg = export_agent_package(&dir, &program, "unscoped-pkg");

    let timestamp = "2024-01-01T00:00:00Z";
    let seed_entries: Vec<serde_json::Value> = (0..10_000)
        .map(|i| {
            serde_json::json!({
                "id": format!("seed-{i}"),
                "content": format!("SEEDED-CONTENT-{i} baseline entry"),
                "source": "Direct",
                "confidence": 0.9,
                "created_at": timestamp,
                "last_accessed": timestamp,
                "access_count": 1,
                "success_associations": 0,
            })
        })
        .collect();
    let target_json = target_store.join("knowledge.json");
    std::fs::create_dir_all(&target_store).unwrap();
    std::fs::write(&target_json, serde_json::to_string(&seed_entries).unwrap()).unwrap();

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);

    let saved: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&target_json).unwrap()).unwrap();
    assert_eq!(saved.len(), 10_001, "import must keep every existing entry");
    let ids: std::collections::HashSet<&str> = saved
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    for i in 0..10_000 {
        let id = format!("seed-{i}");
        assert!(ids.contains(id.as_str()), "import evicted {id}");
    }
    assert!(
        saved
            .iter()
            .any(|entry| entry["content"].as_str() == Some(fact)),
        "import must add the new entry"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_unscoped_package_into_unscoped_store_is_unchanged() {
    let dir = temp_dir("import-unscoped-to-unscoped");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-714-PLAIN";
    let program = seed_knowledge(&dir, "seed-unscoped", &source_store, None, fact);
    let pkg = export_agent_package(&dir, &program, "unscoped-pkg");

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["data"]["imported"], 1);
    assert!(doc["data"]["project_id"].is_null());

    let recalled = recall_knowledge(&dir, "recall-unscoped", &target_store, None, fact);
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "unscoped agent must recall an unscoped import as unsure: {recalled:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_package_with_duplicate_content_reports_and_stores_one_entry() {
    let dir = temp_dir("import-duplicate-content");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-717-DUPLICATE";
    let program = seed_knowledge(&dir, "seed-duplicate", &source_store, None, fact);
    let pkg = export_agent_package(&dir, &program, "duplicate-pkg");
    let duplicate_pkg = dir.join("duplicate.forgepkg.json");
    duplicate_package_entry(&pkg, &duplicate_pkg);

    let imported = forge(&[
        "import",
        "--json",
        duplicate_pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(
        doc["data"]["imported"], 1,
        "duplicate content in one package must report one imported entry: {doc}"
    );

    let target_json = target_store.join("knowledge.json");
    let stored: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&target_json).unwrap()).unwrap();
    assert_eq!(
        stored.len(),
        1,
        "duplicate content in one package must be stored once: {stored:?}"
    );
    assert_eq!(stored[0]["content"], fact);

    let recalled = recall_knowledge(&dir, "recall-duplicate", &target_store, None, fact);
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "target must recall the single imported entry as unsure: {recalled:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_adds_content_held_under_another_project_id_and_recall_finds_it() {
    let dir = temp_dir("import-other-project-id");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-717-OTHER-SCOPE";
    let program = seed_knowledge(
        &dir,
        "seed-other-scope",
        &source_store,
        Some("repo-a"),
        fact,
    );
    let pkg = export_agent_package(&dir, &program, "other-scope-pkg");

    seed_knowledge(
        &dir,
        "seed-target-scope",
        &target_store,
        Some("repo-b"),
        fact,
    );
    let target_json = target_store.join("repo-b").join("knowledge.json");
    let mut stored: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&target_json).unwrap()).unwrap();
    stored[0]["project_id"] = serde_json::json!("old-scope");
    std::fs::write(&target_json, serde_json::to_string_pretty(&stored).unwrap()).unwrap();

    let imported = forge(&[
        "import",
        "--json",
        pkg.to_str().unwrap(),
        "--into",
        target_store.to_str().unwrap(),
        "--project-id",
        "repo-b",
    ]);
    assert_exit(&imported, 0);
    let doc = parse_stdout(&imported);
    assert_eq!(
        doc["data"]["imported"], 1,
        "content held only under another project_id must not block the import: {doc}"
    );

    let recalled = recall_knowledge(&dir, "recall-repo-b", &target_store, Some("repo-b"), fact);
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "repo-b must recall the imported entry as unsure: {recalled:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn importing_the_same_package_twice_adds_nothing_the_second_time() {
    let dir = temp_dir("import-same-package-twice");
    let source_store = dir.join("source");
    let target_store = dir.join("target");
    let fact = "IMPORTED-FACT-717-TWICE";
    let program = seed_knowledge(&dir, "seed-twice", &source_store, None, fact);
    let pkg = export_agent_package(&dir, &program, "twice-pkg");
    let import = |expected: usize| {
        let imported = forge(&[
            "import",
            "--json",
            pkg.to_str().unwrap(),
            "--into",
            target_store.to_str().unwrap(),
            "--project-id",
            "repo-b",
        ]);
        assert_exit(&imported, 0);
        let doc = parse_stdout(&imported);
        assert_eq!(
            doc["data"]["imported"], expected,
            "unexpected import count: {doc}"
        );
    };

    import(1);
    import(0);

    let stored: Vec<serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(target_store.join("repo-b").join("knowledge.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        stored.len(),
        1,
        "second import must not add a duplicate: {stored:?}"
    );
    let recalled = recall_knowledge(&dir, "recall-twice", &target_store, Some("repo-b"), fact);
    assert!(
        recalled
            .iter()
            .any(|line| line.starts_with("UNSURE:") && line.contains(fact)),
        "repo-b must still recall the imported entry as unsure: {recalled:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_includes_entries_from_the_agents_scoped_store() {
    let dir = temp_dir("export-scoped-store");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    {
        let mut scoped =
            KnowledgeStore::new_scoped(&store_arg, Some("repo-a"), None, None).unwrap();
        scoped
            .learn_direct("scoped alpha fact", None, Some(1.0))
            .unwrap();
        scoped
            .learn_direct("scoped beta fact", None, Some(1.0))
            .unwrap();
    }

    let program = dir.join("scoped.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_slash}"
    project_id: "repo-a"
    max_entries: 1
  on ping
    give "pong"
"#
        ),
    )
    .unwrap();
    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["command"], "export");
    assert_eq!(doc["data"]["entries"], 2);

    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let entries = package["knowledge"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let contents: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["content"].as_str())
        .collect();
    assert!(contents.contains(&"scoped alpha fact"), "{contents:?}");
    assert!(contents.contains(&"scoped beta fact"), "{contents:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_only_reads_the_declared_scope_under_a_shared_root() {
    let dir = temp_dir("export-shared-root");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    {
        let mut alpha = KnowledgeStore::new_scoped(&store_arg, Some("repo-a"), None, None).unwrap();
        alpha
            .learn_direct("ALPHA-SCOPE-FACT", None, Some(1.0))
            .unwrap();
    }
    {
        let mut beta = KnowledgeStore::new_scoped(&store_arg, Some("repo-b"), None, None).unwrap();
        beta.learn_direct("BETA-SCOPE-FACT", None, Some(1.0))
            .unwrap();
    }

    let program = dir.join("scopes.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent alpha
  knowledge store: "{store_slash}"
    project_id: "repo-a"
  on ping
    give "a"

agent beta
  knowledge store: "{store_slash}"
    project_id: "repo-b"
  on ping
    give "b"
"#
        ),
    )
    .unwrap();

    for (agent, expected, rejected) in [
        ("alpha", "ALPHA-SCOPE-FACT", "BETA-SCOPE-FACT"),
        ("beta", "BETA-SCOPE-FACT", "ALPHA-SCOPE-FACT"),
    ] {
        let pkg = dir.join(format!("{agent}.forgepkg.json"));
        let exported = forge(&[
            "export",
            "--json",
            program.to_str().unwrap(),
            "--agent",
            agent,
            "--output",
            pkg.to_str().unwrap(),
        ]);
        assert_exit(&exported, 0);
        let doc = parse_stdout(&exported);
        assert_eq!(doc["data"]["entries"], 1);

        let package: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
        let entries = package["knowledge"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        let contents: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry["content"].as_str())
            .collect();
        assert_eq!(contents, vec![expected]);
        assert!(
            !contents.iter().any(|content| content.contains(rejected)),
            "scope {agent} exported the other scope: {contents:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_non_literal_project_id_reads_the_unscoped_store_run_wrote() {
    let dir = temp_dir("export-dynamic-project-id");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    let program = dir.join("dynamic_project.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  memory
    repo: Text
  knowledge store: "{store_slash}"
    project_id: memory.repo
  on start
    learn "DYNAMIC-PROJECT-FACT"
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();
    let run = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&run, 0);
    assert!(
        store.join("knowledge.json").exists(),
        "forge run must write the unscoped store for a non-literal project_id"
    );

    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["data"]["entries"], 1);
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let entries = package["knowledge"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["content"], "DYNAMIC-PROJECT-FACT");

    let config_pkg = dir.join("keeper-config.forgepkg.json");
    let config_export = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--layers",
        "config",
        "--output",
        config_pkg.to_str().unwrap(),
    ]);
    assert_exit(&config_export, 0);
    let config_doc = parse_stdout(&config_export);
    assert_eq!(config_doc["status"], "success");
    assert!(config_pkg.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_templated_store_path_reads_the_store_run_wrote() {
    let dir = temp_dir("export-dynamic-store");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    let store_template = format!("{store_slash}/{{memory.repo}}");
    let program = dir.join("dynamic_store.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  memory
    repo: Text
  knowledge store: "{store_template}"
  on start
    learn "DYNAMIC-STORE-FACT"
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();
    let run = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&run, 0);
    assert!(
        store.join("knowledge.json").exists(),
        "forge run must keep the literal text parts of a templated store path"
    );

    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["data"]["entries"], 1);
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let entries = package["knowledge"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["content"], "DYNAMIC-STORE-FACT");

    let config_pkg = dir.join("keeper-config.forgepkg.json");
    let config_export = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--layers",
        "config",
        "--output",
        config_pkg.to_str().unwrap(),
    ]);
    assert_exit(&config_export, 0);
    let config_doc = parse_stdout(&config_export);
    assert_eq!(config_doc["status"], "success");
    assert!(config_pkg.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_literal_scoped_store_seeded_by_run() {
    let dir = temp_dir("export-scoped-seeded-run");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    let program = dir.join("seeded_scoped.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_slash}"
    project_id: "repo-a"
  on start
    learn "RUN-SEEDED-SCOPED-FACT"
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();
    let run = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );
    assert_exit(&run, 0);
    assert!(
        store.join("repo-a").join("knowledge.json").exists(),
        "forge run must write the literal scoped store"
    );

    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["data"]["entries"], 1);
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let entries = package["knowledge"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["content"], "RUN-SEEDED-SCOPED-FACT");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_unscoped_agent_keeps_legacy_store_behavior() {
    let dir = temp_dir("export-unscoped-store");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().to_string();
    let store_slash = store_arg.replace('\\', "/");
    {
        let mut unscoped = KnowledgeStore::new(&store_arg, None, None).unwrap();
        unscoped
            .learn_direct("legacy unscoped fact", None, Some(1.0))
            .unwrap();
    }

    let program = dir.join("unscoped.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_slash}"
  on ping
    give "pong"
"#
        ),
    )
    .unwrap();
    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["data"]["entries"], 1);

    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    let entries = package["knowledge"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["content"], "legacy unscoped fact");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_rejects_damaged_scoped_store_and_leaves_it_unchanged() {
    let dir = temp_dir("export-damaged-scoped");
    let store = dir.join("ks");
    let scoped_dir = store.join("repo-a");
    std::fs::create_dir_all(&scoped_dir).unwrap();
    let json_path = scoped_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store.to_string_lossy().replace('\\', "/");

    let program = dir.join("keeper.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
    project_id: "repo-a"
  on ping
    give "pong"
"#
        ),
    )
    .unwrap();
    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 1);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["status"], "error");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg) && message.contains("knowledge.json"),
        "error must name the scoped store path: {doc}"
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
    assert!(
        !pkg.exists(),
        "export must not write a package on a damaged scoped store"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_missing_scoped_store_writes_zero_entries_and_exits_zero() {
    let dir = temp_dir("export-missing-scoped");
    let store = dir.join("ks");
    let store_arg = store.to_string_lossy().replace('\\', "/");
    let program = dir.join("keeper.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
    project_id: "repo-missing"
  on ping
    give "pong"
"#
        ),
    )
    .unwrap();
    let pkg = dir.join("keeper.forgepkg.json");
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        pkg.to_str().unwrap(),
    ]);
    assert_exit(&exported, 0);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["entries"], 0);
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
    assert!(package["knowledge"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_damaged_knowledge_store_fails_without_running_handler() {
    let dir = temp_dir("damaged-store-agent");
    let store_dir = dir.join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let program = dir.join("damaged_agent.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
  on start
    say "HANDLER-RAN"
    retire

  if stuck for 3 turns
    escalate to human

fn main
  spawn keeper as "a"
"#
        ),
    )
    .unwrap();

    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );

    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg) && message.contains("knowledge.json"),
        "error must name the store path '{store_arg}', got: {message}"
    );
    assert!(
        !doc.to_string().contains("HANDLER-RAN"),
        "no handler may run with a damaged store: {doc}"
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_system_damaged_knowledge_store_fails_without_running_handler() {
    let dir = temp_dir("system-damaged-store");
    let store_dir = dir.join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let program = dir.join("damaged_system.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
  on start
    say "HANDLER-RAN"
    retire

system damaged_system
  use
    solo: keeper
"#
        ),
    )
    .unwrap();

    let output = forge_env(
        &["run", "--json", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
    );

    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg) && message.contains("knowledge.json"),
        "error must name the store path '{store_arg}', got: {message}"
    );
    assert!(
        !doc.to_string().contains("HANDLER-RAN"),
        "no handler may run with a damaged store: {doc}"
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_and_import_reject_damaged_knowledge_store() {
    let dir = temp_dir("damaged-store-export-import");
    let store_dir = dir.join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");

    let program = dir.join("keeper.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
  on ping
    give "pong"
"#
        ),
    )
    .unwrap();
    let pkg = dir.join("keeper.forgepkg.json");
    let pkg_arg = pkg.to_string_lossy().to_string();
    let exported = forge(&[
        "export",
        "--json",
        program.to_str().unwrap(),
        "--output",
        &pkg_arg,
    ]);
    assert_exit(&exported, 1);
    let doc = parse_stdout(&exported);
    assert_eq!(doc["status"], "error");
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains(&store_arg),
        "export error must name the store path: {doc}"
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
    assert!(
        !pkg.exists(),
        "export must not write a package on a damaged store"
    );

    // Build a valid package from an agent without a knowledge store.
    let clean_pkg = dir.join("clean.forgepkg.json");
    let clean_pkg_arg = clean_pkg.to_string_lossy().to_string();
    let clean_export = forge(&[
        "export",
        "--json",
        "tests/fixtures/echo_agent.forge",
        "--output",
        &clean_pkg_arg,
    ]);
    assert_exit(&clean_export, 0);

    let into = dir.join("damaged_into");
    let into_json = into.join("knowledge.json");
    std::fs::create_dir_all(&into_json).unwrap();
    let into_arg = into.to_string_lossy().to_string();
    let imported = forge(&["import", "--json", &clean_pkg_arg, "--into", &into_arg]);
    assert_exit(&imported, 1);
    let doc = parse_stdout(&imported);
    assert_eq!(doc["status"], "error");
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("knowledge.json"),
        "import error must name the damaged file: {doc}"
    );
    assert!(
        into_json.is_dir(),
        "import must leave the damaged path intact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── send, wake, store ───────────────────────────────────────────

#[test]
fn send_json_returns_the_handler_value() {
    let dir = temp_dir("send");
    let storage = dir.join("storage");
    let output = forge_env(
        &["send", "--json", "tests/fixtures/echo_agent.forge", "ping"],
        &[
            ("FORGE_MOCK", "1"),
            ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
        ],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["agent"], "echo");
    assert_eq!(doc["data"]["result"], "pong");
    // The send path carries a cost tracker now: a deterministic handler spent
    // nothing, and that is a measured `0.0`, not `null` (#475).
    assert_eq!(doc["cost"], 0.0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_json_reports_llm_handler_spend() {
    let dir = temp_dir("send-cost");
    let storage = dir.join("storage");
    let config = priced_mock_config(&dir);
    let output = forge_env(
        &["send", "--json", "tests/fixtures/say_agent.forge", "ask"],
        &[
            ("FORGE_CONFIG", &config),
            ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
        ],
    );
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert!(
        doc["cost"].as_f64().unwrap() > 0.0,
        "the handler's LLM spend must reach the envelope's cost: {doc}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_json_keeps_the_handler_say_out_of_stdout() {
    let dir = temp_dir("send-say");
    let storage = dir.join("storage");
    let envs = [
        ("FORGE_MOCK", "1"),
        ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
    ];

    let output = forge_env(
        &["send", "--json", "tests/fixtures/say_agent.forge", "ping"],
        &envs,
    );
    assert_exit(&output, 0);
    // One JSON document on the whole stdout: a handler `say` leaking here would
    // break this parse.
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["result"], "pong");
    assert_eq!(
        doc["data"]["output"],
        serde_json::json!(["handler says ping"])
    );

    // Human mode keeps the handler's `say` and the returned value.
    let human = forge_env(&["send", "tests/fixtures/say_agent.forge", "ping"], &envs);
    assert_exit(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("handler says ping") && stdout.contains("pong"),
        "human send should print the say and the value: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_retire_is_success_and_persists_memory() {
    let dir = temp_dir("send-retire");
    let storage = dir.join("storage");
    let program = dir.join("retire_agent.forge");
    std::fs::write(
        &program,
        r#"agent saver
  memory
    note: Text
  on remember
    memory.note = "kept"
    say "remembered"
    retire
  on report
    say "note={memory.note}"
    give memory.note
"#,
    )
    .unwrap();
    let envs = [
        ("FORGE_MOCK", "1"),
        ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
    ];
    let program_arg = program.to_str().unwrap();

    let remember = forge_env(&["send", program_arg, "remember"], &envs);
    assert_exit(&remember, 0);
    assert!(
        String::from_utf8_lossy(&remember.stdout).contains("remembered"),
        "retiring handler output must be shown: {}",
        String::from_utf8_lossy(&remember.stdout)
    );
    assert!(
        remember.stderr.is_empty(),
        "a retire is not an error: {}",
        String::from_utf8_lossy(&remember.stderr)
    );

    let report = forge_env(&["send", program_arg, "report"], &envs);
    assert_exit(&report, 0);
    assert!(
        String::from_utf8_lossy(&report.stdout).contains("note=kept"),
        "retire must persist memory: {}",
        String::from_utf8_lossy(&report.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_json_retire_is_a_success_envelope_and_persists_memory() {
    let dir = temp_dir("send-retire-json");
    let storage = dir.join("storage");
    let program = dir.join("retire_agent.forge");
    std::fs::write(
        &program,
        r#"agent saver
  memory
    note: Text
  on remember
    memory.note = "kept"
    say "remembered"
    retire
  on report
    say "note={memory.note}"
    give memory.note
"#,
    )
    .unwrap();
    let envs = [
        ("FORGE_MOCK", "1"),
        ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
    ];
    let program_arg = program.to_str().unwrap();

    let remember = forge_env(&["send", "--json", program_arg, "remember"], &envs);
    assert_exit(&remember, 0);
    assert!(
        remember.stderr.is_empty(),
        "a retire is not an error: {}",
        String::from_utf8_lossy(&remember.stderr)
    );
    let doc = parse_stdout(&remember);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["command"], "send");
    assert!(
        doc["data"]["result"].is_null(),
        "a retire has no result: {doc}"
    );
    assert_eq!(doc["data"]["output"], serde_json::json!(["remembered"]));

    let report = forge_env(&["send", "--json", program_arg, "report"], &envs);
    assert_exit(&report, 0);
    let doc = parse_stdout(&report);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["result"], "kept");
    assert_eq!(doc["data"]["output"], serde_json::json!(["note=kept"]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_repl_retire_stops_the_loop_without_an_error() {
    let dir = temp_dir("agent-repl-retire");
    let program = dir.join("repl_retire.forge");
    std::fs::write(
        &program,
        r#"agent repl
  on fire
    say "fired"
    retire
  on after
    say "SECOND-RAN"
    give "second"
"#,
    )
    .unwrap();

    let output = forge_env_stdin(
        &["agent", program.to_str().unwrap()],
        &[("FORGE_MOCK", "1")],
        "fire\nafter\n",
    );
    assert_exit(&output, 0);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("fired"), "handler output missing: {stdout}");
    assert!(
        !stdout.contains("SECOND-RAN"),
        "the event after retire must not run: {stdout}"
    );
    assert!(
        !stderr.contains("error"),
        "retire must not print an error line: {stderr}"
    );
    assert!(
        stdout.contains("bye!"),
        "the REPL must still close with bye!: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_json_damaged_knowledge_store_fails_without_running_handler() {
    let dir = temp_dir("send-damaged-store");
    let storage = dir.join("storage");
    let store_dir = dir.join("ks");
    std::fs::create_dir_all(&store_dir).unwrap();
    let json_path = store_dir.join("knowledge.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&json_path, damaged).unwrap();
    let store_arg = store_dir.to_string_lossy().replace('\\', "/");
    let program = dir.join("damaged_agent.forge");
    std::fs::write(
        &program,
        format!(
            r#"agent keeper
  knowledge store: "{store_arg}"
  on ping
    say "HANDLER-RAN"
    give "pong"
"#
        ),
    )
    .unwrap();

    let output = forge_env(
        &["send", "--json", program.to_str().unwrap(), "ping"],
        &[
            ("FORGE_MOCK", "1"),
            ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
        ],
    );

    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&store_arg) && message.contains("knowledge.json"),
        "error must name the store path '{store_arg}', got: {message}"
    );
    assert!(
        !doc.to_string().contains("HANDLER-RAN"),
        "no handler may run with a damaged store: {doc}"
    );
    assert_eq!(std::fs::read(&json_path).unwrap(), damaged);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wake_and_store_json() {
    let dir = temp_dir("wake");
    let storage = dir.join("storage");
    let storage_arg = storage.to_string_lossy().to_string();
    std::fs::create_dir_all(&storage).unwrap();

    let listed = forge_env(
        &["wake", "list", "--json"],
        &[("FORGE_STORAGE_ROOT", &storage_arg)],
    );
    assert_exit(&listed, 0);
    let doc = parse_stdout(&listed);
    assert_eq!(doc["command"], "wake");
    assert_eq!(doc["data"]["action"], "list");
    assert_eq!(doc["data"]["triggers"].as_array().unwrap().len(), 0);

    let recovered = forge(&["store", "recover", "--json", "--root", &storage_arg]);
    assert_exit(&recovered, 0);
    let doc = parse_stdout(&recovered);
    assert_eq!(doc["data"]["action"], "recover");
    assert_eq!(doc["data"]["broken"], 0);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── out-of-scope commands ───────────────────────────────────────

#[test]
fn out_of_scope_commands_report_unsupported() {
    let cases: Vec<Vec<&str>> = vec![
        vec!["serve", "--json", "examples/basics/hello.forge"],
        vec!["agent", "--json", "examples/basics/hello.forge"],
        vec!["agent-inspect", "--json", "examples/basics/hello.forge"],
        vec!["fleet", "--json", "--spec", "a logger"],
    ];
    for args in cases {
        let output = forge_env(&args, &[("FORGE_MOCK", "1")]);
        assert_exit(&output, 1);
        let doc = parse_stdout(&output);
        let command = doc["command"].as_str().unwrap().to_string();
        assert_eq!(doc["status"], "error");
        assert_eq!(doc["error"]["type"], "unsupported");
        assert!(
            doc["error"]["message"].as_str().unwrap().contains(&command),
            "message should name the command: {doc}"
        );
    }
}

// ── usage errors (#475) ─────────────────────────────────────────

#[test]
fn usage_error_exits_one_with_a_json_envelope() {
    // Missing required argument.
    let missing = forge(&["check", "--json"]);
    assert_exit(&missing, 1);
    let doc = parse_stdout(&missing);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "check");
    assert_eq!(doc["error"]["type"], "usage");
    assert_eq!(doc["error"]["suggestion"], "run forge check --help");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("Usage"), "clap's message: {message}");
    assert!(!message.contains('\u{1b}'), "no ANSI in JSON: {message:?}");

    // Unknown flag.
    let unknown = forge(&["run", "--json", "--bogus", "examples/basics/hello.forge"]);
    assert_exit(&unknown, 1);
    let doc = parse_stdout(&unknown);
    assert_eq!(doc["command"], "run");
    assert_eq!(doc["error"]["type"], "usage");
    assert_eq!(doc["error"]["suggestion"], "run forge run --help");

    // FORGE_OUTPUT=json is the other JSON trigger.
    let env_mode = forge_env(&["check"], &[("FORGE_OUTPUT", "json")]);
    assert_exit(&env_mode, 1);
    let doc = parse_stdout(&env_mode);
    assert_eq!(doc["command"], "check");
    assert_eq!(doc["error"]["type"], "usage");

    // No subcommand at all: empty `command`, top-level help suggestion.
    let bare = forge(&["--json"]);
    assert_exit(&bare, 1);
    let doc = parse_stdout(&bare);
    assert_eq!(doc["command"], "");
    assert_eq!(doc["error"]["suggestion"], "run forge --help");
}

#[test]
fn usage_error_exits_one_in_human_mode() {
    for args in [
        vec!["check"],
        vec!["run", "--bogus", "examples/basics/hello.forge"],
    ] {
        let output = forge_env(&args, &[("FORGE_MOCK", "1")]);
        // Exit 1, never clap's 2: exit 2 means "warnings only" and nothing else.
        assert_ne!(
            output.status.code(),
            Some(2),
            "a usage error must not collide with the warnings-only code: {args:?}"
        );
        assert_exit(&output, 1);
        assert!(
            output.stdout.is_empty(),
            "human usage errors keep stdout empty: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Usage"),
            "clap's message goes to stderr for {args:?}: {stderr}"
        );
    }
}

#[test]
fn help_and_version_keep_exit_zero() {
    let help = forge(&["--help"]);
    assert_exit(&help, 0);
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage"));

    let sub_help = forge(&["check", "--help"]);
    assert_exit(&sub_help, 0);
    assert!(String::from_utf8_lossy(&sub_help.stdout).contains("Usage"));

    let version = forge(&["--version"]);
    assert_exit(&version, 0);
    assert!(
        String::from_utf8_lossy(&version.stdout).starts_with("forge "),
        "version output: {:?}",
        String::from_utf8_lossy(&version.stdout)
    );
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("forge-cli-json-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// A `forge.config.toml` whose mock provider bills like a paid one, so tests
/// can assert that LLM spend reaches the envelope's `cost` without a real
/// provider (the default mock is free).
fn priced_mock_config(dir: &std::path::Path) -> String {
    let path = dir.join("forge.config.toml");
    std::fs::write(
        &path,
        "[llm]\n\
         default = \"mock\"\n\n\
         [providers.mock]\n\
         type = \"mock\"\n\n\
         [providers.mock.capabilities]\n\
         cost_per_1k_input = 1.0\n\
         cost_per_1k_output = 1.0\n",
    )
    .expect("write priced mock config");
    path.to_string_lossy().to_string()
}

// ── parse and explain ───────────────────────────────────────────

#[test]
fn parse_json_reports_ast_and_parse_errors() {
    let output = forge(&["parse", "--json", "examples/basics/hello.forge"]);
    assert_exit(&output, 0);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["command"], "parse");
    assert!(
        doc["data"]["ast"].as_str().unwrap().contains("FnMain"),
        "parse --json should carry the AST tree: {}",
        doc["data"]["ast"]
    );

    let bad = forge(&["parse", "--json", "examples/errors/does-not-exist.forge"]);
    assert_exit(&bad, 1);
    let doc = parse_stdout(&bad);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "io");
}

#[test]
fn explain_json_lists_and_explains_codes() {
    let one = forge(&["explain", "--json", "E020"]);
    assert_exit(&one, 0);
    let doc = parse_stdout(&one);
    assert_eq!(doc["data"]["code"], "E020");
    assert!(!doc["data"]["explain"].as_str().unwrap().is_empty());

    let list = forge(&["explain", "--json", "--list"]);
    assert_exit(&list, 0);
    let doc = parse_stdout(&list);
    assert!(doc["data"]["codes"].as_array().unwrap().len() > 10);

    let unknown = forge(&["explain", "--json", "E999"]);
    assert_exit(&unknown, 1);
    let doc = parse_stdout(&unknown);
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["code"], serde_json::Value::Null);
}

// ── #485 — surfaces removed with the web app stack ──────────────

#[test]
fn serve_watch_reports_the_v0_3_removal() {
    let human = forge(&["serve", "--watch", "examples/basics/hello.forge"]);
    assert_exit(&human, 1);
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains(
            "`forge serve --watch` was removed in v0.3: hot reload belongs to the app, not the language (see CHANGELOG, #485)"
        ),
        "stderr: {stderr}"
    );

    // `--json` mode gets the usual usage envelope rather than clap's stderr text.
    let json = forge(&["serve", "--json", "--watch", "examples/basics/hello.forge"]);
    assert_exit(&json, 1);
    let doc = parse_stdout(&json);
    assert_eq!(doc["command"], "serve");
    assert_eq!(doc["error"]["type"], "usage");
    assert!(
        doc["error"]["message"].as_str().unwrap().contains(
            "`forge serve --watch` was removed in v0.3: hot reload belongs to the app, not the language (see CHANGELOG, #485)"
        ),
        "{doc}"
    );
}

#[test]
fn config_with_server_static_reports_the_v0_3_removal() {
    let dir = temp_dir("server-static");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        "[llm]\n\
         default = \"mock\"\n\n\
         [providers.mock]\n\
         type = \"mock\"\n\n\
         [server.static]\n\
         root = \"public\"\n",
    )
    .expect("write config");

    let output = forge_env(
        &["check", "--json", "examples/basics/hello.forge"],
        &[("FORGE_CONFIG", config.to_str().unwrap())],
    );
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    assert_eq!(doc["status"], "error");
    assert_eq!(
        doc["error"]["message"],
        "`[server.static]` was removed in v0.3: serve static files from the app or a web server (see CHANGELOG, #485)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn asset_call_is_an_e160_with_the_removal_help() {
    let dir = temp_dir("asset-call");
    let program = dir.join("asset.forge");
    std::fs::write(&program, "fn main\n  say asset(\"logo.png\")\n").expect("write program");

    let output = forge(&["check", "--json", program.to_str().unwrap()]);
    assert_exit(&output, 1);
    let doc = parse_stdout(&output);
    let diagnostic = &doc["data"]["diagnostics"][0];
    assert_eq!(diagnostic["code"], "E160");
    assert_eq!(
        diagnostic["help"],
        "`asset()` was removed in v0.3 with static file serving (see CHANGELOG, #485)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── #683 — broken provider charges stay non-negative and schema-valid ────────

mod broken_charges {
    use async_trait::async_trait;
    use forge::cli_output::{Envelope, RunSummary};
    use forge::llm::cost_tracker::CostTracker;
    use forge::llm::providers::mock::MockProvider;
    use forge::llm::registry::ProviderRegistry;
    use forge::llm::{
        CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
    };
    use forge::runtime::executor::TaskExecutor;
    use forge::tracer::Tracer;
    use std::sync::Arc;

    /// A priced mock whose completion reports a caller-chosen charge, including
    /// broken accounting values (`-1.0`, `NaN`, `inf`). Mirrors the broken-charge
    /// provider pattern from `tests/adoption_budget_tests.rs`.
    struct BrokenChargeProvider {
        name: String,
        inner: MockProvider,
        charge: f32,
    }

    #[async_trait]
    impl LLMProvider for BrokenChargeProvider {
        fn name(&self) -> &str {
            &self.name
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            self.inner.capabilities()
        }

        async fn complete(
            &self,
            req: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            let mut response = self.inner.complete(req).await?;
            response.cost_usd = self.charge;
            Ok(response)
        }
    }

    #[tokio::test]
    async fn summary_cost_is_non_negative_and_schema_valid_for_broken_charges() {
        let program = forge::parser::parse(
            "use\n  llm.reason\n\nfn main\n  answer = reason \"broken charge\"\n  say answer\n",
        )
        .expect("parse program");
        let schema = forge::cli_schema::envelope_for("run").expect("run schema");
        let validator = jsonschema::validator_for(&schema).expect("compile run schema");

        for charge in [-1.0f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut registry = ProviderRegistry::new("broken");
            registry.register(
                "broken",
                Arc::new(BrokenChargeProvider {
                    name: "broken".to_string(),
                    inner: MockProvider::new("broken")
                        .with_default("mock response")
                        .with_cost(Some(1.0), Some(1.0)),
                    charge,
                }),
            );
            let providers = Arc::new(registry);
            let tracer = Tracer::counting();
            let executor = TaskExecutor::new(program.clone(), providers, Some(tracer.clone()))
                .with_cost_tracker(CostTracker::new(None, 100))
                .with_stdout_echo(false);
            executor.run().await.unwrap_or_else(|e| {
                panic!("broken charge {charge} must not fail without a budget: {e}")
            });

            let summary = RunSummary::collect(&tracer.stats().snapshot());
            let summary_json = serde_json::to_value(&summary).expect("serialize summary");
            assert_eq!(
                summary_json["cost_usd"].as_f64(),
                Some(0.0),
                "broken charge {charge} must contribute no spend: {summary_json}"
            );
            assert!(
                summary_json["outside_agent"]["cost_usd"]
                    .as_f64()
                    .is_some_and(|cost| cost >= 0.0),
                "outside_agent cost must be non-negative: {summary_json}"
            );
            for row in summary_json["by_agent"].as_array().expect("by_agent array") {
                assert!(
                    row["cost_usd"].as_f64().is_some_and(|cost| cost >= 0.0),
                    "agent row cost must be non-negative: {summary_json}"
                );
            }
            assert!(
                summary_json["tokens_in"]
                    .as_u64()
                    .is_some_and(|tokens| tokens > 0),
                "tokens still count when the charge is broken: {summary_json}"
            );
            assert!(
                summary_json["llm_calls"].as_u64().unwrap() >= 1,
                "the call is still traced: {summary_json}"
            );

            let envelope = Envelope::success(
                "run",
                serde_json::json!({
                    "file": "broken.forge",
                    "output": [],
                    "result": serde_json::Value::Null,
                    "summary": summary_json,
                }),
                "broken charge",
            )
            .with_cost(summary.cost_usd);
            let doc = serde_json::to_value(&envelope).expect("serialize envelope");
            let errors: Vec<String> = validator
                .iter_errors(&doc)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect();
            assert!(
                errors.is_empty(),
                "broken charge {charge} output must validate:\n{}\n{doc:#?}",
                errors.join("\n")
            );
        }
    }
}
