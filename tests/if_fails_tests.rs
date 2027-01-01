// Task `if fails` runtime, checker-facing trace and entry-point coverage (#875).

mod common;

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::AgentProcess;
use forge::runtime::command_manager::CommandManager;
use forge::runtime::confidence::ConfidentValue;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

fn priced_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(
            MockProvider::new("mock")
                .with_default("priced response")
                .with_cost(Some(1.0), Some(1.0)),
        ),
    );
    Arc::new(registry)
}

struct FailingProvider {
    name: String,
    caps: ProviderCapabilities,
}

#[async_trait]
impl LLMProvider for FailingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        Err(ProviderError::Unavailable {
            provider: self.name.clone(),
            reason: "provider unreachable".to_string(),
        })
    }
}

fn failing_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FailingProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
        }),
    );
    Arc::new(registry)
}

struct SealOnCompleteProvider {
    name: String,
    caps: ProviderCapabilities,
    owner: RunOwner,
}

#[async_trait]
impl LLMProvider for SealOnCompleteProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.owner.seal();
        Ok(CompletionResponse {
            content: "sealed".to_string(),
            tool_calls: Vec::new(),
            tokens_in: 1,
            tokens_out: 1,
            latency_ms: 1,
            model_used: "mock-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd: 0.0,
            confidence: forge::llm::AnswerConfidence::measured(0.85),
        })
    }
}

async fn run_with(
    src: &str,
    providers: Arc<ProviderRegistry>,
    configure: impl FnOnce(TaskExecutor) -> TaskExecutor,
) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    let program = forge::parser::parse(src).expect("test source must parse");
    let executor = configure(
        TaskExecutor::new(program, providers, Some(Tracer::counting())).with_stdout_echo(false),
    );
    let result = executor.run().await;
    (result, executor.outputs())
}

async fn run(src: &str) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    run_with(src, mock_registry(), |e| e).await
}

fn mock_config(dir: &std::path::Path) -> std::path::PathBuf {
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .expect("write config");
    config
}

fn clean_cmd(dir: &std::path::Path, config: Option<&std::path::Path>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir).env("HOME", dir);
    match config {
        Some(path) => cmd.env("FORGE_CONFIG", path),
        None => cmd.env_remove("FORGE_CONFIG"),
    };
    for key in [
        "FORGE_APP_CONFIG",
        "FORGE_OUTPUT",
        "FORGE_PROVIDER",
        "FORGE_TRACE",
        "FORGE_STORAGE_ROOT",
        "FORGE_BUDGET",
        "FORGE_MOCK",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn assert_trace_handled(stderr: &str, task: &str, error_kind: &str) {
    let found = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|frame| {
            frame["event"] == "task_return"
                && frame["task"] == task
                && frame["handled_by"] == "if_fails"
                && frame["error_kind"] == error_kind
        });
    assert!(
        found,
        "expected a task_return frame for {task} handled by if_fails with `{error_kind}`: {stderr}"
    );
}

const ISSUE_PROGRAM: &str = r#"task risky
  gives Text
  do
    say "trying"
    x = 1 / 0
    give "value {x}"
  if fails
    say "recovering"
    give "recovered"

fn main
  r = risky()
  say "result: {r}"
"#;

#[tokio::test]
async fn issue_program_runs_through_the_real_binary() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("issue.forge");
    std::fs::write(&program, ISSUE_PROGRAM).unwrap();

    let output = clean_cmd(dir.path(), None)
        .arg("run")
        .arg(&program)
        .env("FORGE_MOCK", "1")
        .output()
        .await
        .expect("run forge");
    assert!(
        output.status.success(),
        "forge run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["trying", "recovering", "result: recovered"]);
}

#[tokio::test]
async fn trace_shows_failure_kind_and_if_fails_handling() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("issue.forge");
    std::fs::write(&program, ISSUE_PROGRAM).unwrap();

    let run = clean_cmd(dir.path(), None)
        .args(["run", "--json"])
        .arg(&program)
        .env("FORGE_MOCK", "1")
        .env("FORGE_TRACE", "1")
        .output()
        .await
        .expect("run forge");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let envelope: serde_json::Value = serde_json::from_slice(&run.stdout).expect("json envelope");
    assert_eq!(
        envelope["data"]["output"],
        serde_json::json!(["trying", "recovering", "result: recovered"])
    );
    let trace = String::from_utf8_lossy(&run.stderr);
    assert_trace_handled(&trace, "risky", "division_by_zero");
    assert!(
        !trace.contains("division by zero"),
        "raw error text must stay out of the trace: {trace}"
    );

    let trace_file = clean_cmd(dir.path(), None)
        .args(["trace"])
        .arg(&program)
        .env("FORGE_MOCK", "1")
        .output()
        .await
        .expect("run forge trace");
    assert!(
        trace_file.status.success(),
        "{}",
        String::from_utf8_lossy(&trace_file.stderr)
    );
    let trace = String::from_utf8_lossy(&trace_file.stderr);
    assert_trace_handled(&trace, "risky", "division_by_zero");
    assert!(
        !trace.contains("division by zero"),
        "raw error text must stay out of the trace: {trace}"
    );
}

#[tokio::test]
async fn is_expression_failure_runs_if_fails_and_block_without_give_returns_unit() {
    let src = r#"task risky
  gives Number
  is 1 / 0
  if fails
    give 42

task failed_without_give
  gives Number
  do
    x = 1 / 0
    give x
  if fails
    say "failed"

task succeeded_without_give
  gives Number
  do
    say "ok"

fn main
  say risky()
  say failed_without_give()
  say succeeded_without_give()
"#;
    let (result, outputs) = run(src).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["42", "failed", "()", "ok", "()"]);
}

#[tokio::test]
async fn if_fails_sees_parameters_at_their_original_value() {
    let src = r#"task risky
  needs n: Number
  gives Number
  do
    n = 99
    x = 1 / 0
    give n
  if fails
    give n + 1

fn main
  say risky(10)
"#;
    let (result, outputs) = run(src).await;
    result.expect("if fails must recover");
    assert_eq!(outputs, vec!["11"]);
}

#[tokio::test]
async fn if_fails_handles_find_command_and_skill_errors() {
    let find_src = r#"task risky
  gives Text
  do
    found = find "missing"
    give "no"
  if fails
    give "find-recovered"

fn main
  say risky()
"#;
    let (result, outputs) = run(find_src).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["find-recovered"]);

    let command_src = r#"task risky
  gives Text
  do
    c = command ["/definitely/not/a/forge-binary-875"]
    give c.stdout
  if fails
    give "command-recovered"

fn main
  say risky()
"#;
    let (result, outputs) = run(command_src).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["command-recovered"]);

    let skill_src = r#"task risky
  gives Text
  do
    r = skill.demo.run("x")
    give r
  if fails
    give "skill-recovered"

fn main
  say risky()
"#;
    let (result, outputs) = run(skill_src).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["skill-recovered"]);
}

#[tokio::test]
async fn if_fails_handles_provider_error() {
    let src = r#"use
  llm.reason

task risky
  gives Text
  do
    r = reason "probe"
    give r
  if fails
    give "provider-recovered"

fn main
  say risky()
"#;
    let (result, outputs) = run_with(src, failing_registry(), |e| e).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["provider-recovered"]);
}

#[tokio::test]
async fn if_fails_handles_error_from_a_called_task() {
    let src = r#"task inner
  gives Text
  do
    x = 1 / 0
    give "no"

task outer
  gives Text
  do
    r = inner()
    give r
  if fails
    give "outer-recovered"

fn main
  say outer()
"#;
    let (result, outputs) = run(src).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(outputs, vec!["outer-recovered"]);
}

#[tokio::test]
async fn nested_task_inner_handling_is_invisible_to_outer() {
    let src = r#"task inner
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "inner-recovered"

task outer
  gives Text
  do
    r = inner()
    give "outer:{r}"
  if fails
    give "outer-failed"

fn main
  say outer()
"#;
    let (result, outputs) = run(src).await;
    result.expect("both tasks succeed");
    assert_eq!(outputs, vec!["outer:inner-recovered"]);
}

#[tokio::test]
async fn nested_task_inner_block_failure_is_handled_by_outer() {
    let src = r#"task inner
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    y = 1 / 0
    give "no2"

task outer
  gives Text
  do
    r = inner()
    give "outer:{r}"
  if fails
    give "outer-recovered"

fn main
  say outer()
"#;
    let (result, outputs) = run(src).await;
    result.expect("outer handles the inner block error");
    assert_eq!(outputs, vec!["outer-recovered"]);
}

#[tokio::test]
async fn budget_error_passes_through_if_fails() {
    let src = r#"use
  llm.reason

task caught
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "caught-ok"

task spend
  gives Text
  do
    r = reason "budget probe"
    give r
  if fails
    say "BAD"
    give "fallback"

fn main
  say caught()
  say spend()
"#;
    let tracker = CostTracker::new(Some(0.001), 100);
    let (result, outputs) = run_with(src, priced_registry(), |e| {
        e.with_cost_tracker(tracker.clone())
    })
    .await;
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "unexpected result: {result:?}"
    );
    assert_eq!(outputs, vec!["caught-ok"]);
}

#[tokio::test]
async fn give_and_exit_are_not_failures_for_if_fails() {
    let src = r#"task caught
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "caught-ok"

task giver
  gives Text
  do
    give "given"
  if fails
    say "BAD-GIVE"
    give "fallback"

task exiter
  gives Text
  do
    proc.exit(7)
    give "no"
  if fails
    say "BAD-EXIT"
    give "fallback"

fn main
  say caught()
  say giver()
  say exiter()
"#;
    let (result, outputs) = run(src).await;
    assert!(matches!(result, Err(RuntimeError::Exit(7))), "{result:?}");
    assert_eq!(outputs, vec!["caught-ok", "given"]);
}

#[tokio::test]
async fn try_and_if_fails_do_not_catch_retire() {
    let src = r#"task quitter
  gives Text
  do
    retire
    give "no"
  if fails
    say "BAD"
    give "caught"

fn main
  say try quitter() or "caught"
"#;
    let (result, outputs) = run(src).await;
    assert!(result.is_ok(), "{result:?}");
    assert!(outputs.is_empty(), "{outputs:?}");
}

#[tokio::test]
async fn stop_refusals_pass_through_if_fails() {
    let src = r#"task runner
  gives Text
  do
    c = exec "echo hi"
    give c
  if fails
    say "BAD-EXEC"
    give "fallback"

task spawner
  gives Text
  do
    spawn helper as "h"
    give "spawned"
  if fails
    say "BAD-SPAWN"
    give "fallback"

agent helper
  on start
    say "helper"

fn main
  say runner()
"#;
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "exec refused: the run is stopping"),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());

    let spawn_src = src.replace("say runner()", "say spawner()");
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(&spawn_src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "spawn refused: the run is stopping"),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());
}

#[tokio::test]
async fn background_command_stop_refusal_passes_through_try_and_if_fails() {
    let if_fails_src = r#"task backgrounder
  gives Text
  do
    c = command "sleep 1" background true
    give c
  if fails
    say "BAD-BG"
    give "fallback"

fn main
  say backgrounder()
"#;
    let manager = Arc::new(std::sync::Mutex::new(CommandManager::new()));
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(if_fails_src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_command_manager(manager)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "run stopped"),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());

    let try_src = r#"task backgrounder
  gives Text
  do
    c = command "sleep 1" background true
    give c

fn main
  say try backgrounder() or "BAD-TRY"
"#;
    let manager = Arc::new(std::sync::Mutex::new(CommandManager::new()));
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(try_src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_command_manager(manager)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "run stopped"),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());
}

#[tokio::test]
async fn ordinary_error_after_stop_runs_no_fallback_or_block() {
    let src = r#"task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    say "BAD-BLOCK"
    give "caught"

fn main
  say risky()
"#;
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::DivisionByZero)),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());

    let try_src = src.replace("say risky()", "say try risky() or \"BAD-TRY\"");
    let owner = RunOwner::new();
    owner.seal();
    let program = forge::parser::parse(&try_src).expect("parse");
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_stdout_echo(false)
        .with_run_owner(owner);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::DivisionByZero)),
        "{result:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());
}

#[tokio::test]
async fn inbox_overflow_passes_through_if_fails() {
    let src = r#"#! boundary: server

event Item
  n: Number

task caught
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "caught-ok"

task emitter
  gives Text
  do
    emit Item(n: 1)
    give "sent"
  if fails
    say "BAD"
    give "fallback"

endpoint probe() -> Text
  c = caught()
  say c
  e = emitter()
  give e
"#;
    let program = forge::parser::parse(src).expect("parse");
    let bus = EventBus::new_shared(None);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into("Item", "full", None, tx.clone());
    tx.try_send(EventPayload {
        event_name: "Item".to_string(),
        args: Vec::new(),
        source_agent: "sender".to_string(),
        fields: HashMap::new(),
    })
    .unwrap();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::counting()))
        .with_event_bus(bus.clone())
        .with_stdout_echo(false);
    let result = executor.exec_endpoint("probe", HashMap::new(), None).await;
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "{result:?}"
    );
    assert_eq!(executor.outputs(), vec!["caught-ok"]);
}

#[tokio::test]
async fn overflow_during_if_fails_block_fails_task_unhandled() {
    let src = r#"event Item
  n: Number

task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    say "block-ran"
    emit Item(n: 1)
    give "recovered"

fn main
  say risky()
"#;
    let program = forge::parser::parse(src).expect("parse");
    let bus = EventBus::new_shared(None);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    bus.write()
        .await
        .subscribe_into("Item", "full", None, tx.clone());
    tx.try_send(EventPayload {
        event_name: "Item".to_string(),
        args: Vec::new(),
        source_agent: "sender".to_string(),
        fields: HashMap::new(),
    })
    .unwrap();
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer.clone()))
        .with_event_bus(bus)
        .with_stdout_echo(false);
    let result = executor.run().await;
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "{result:?}"
    );
    assert_eq!(executor.outputs(), vec!["block-ran"]);
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, frame)| name == "task_return"
            && frame["task"] == "risky"
            && frame["success"] == false
            && frame.get("handled_by").is_none()),
        "a block that fails must not mark the task handled: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|(_, frame)| frame["handled_by"] == "if_fails"),
        "a block that fails must not emit a handled frame: {log:?}"
    );
}

#[tokio::test]
async fn stop_during_if_fails_block_fails_task_unhandled() {
    let if_fails_src = r#"use
  llm.reason

task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    say "block-ran"
    r = reason "seal probe"
    c = exec "echo hi"
    give c

fn main
  say risky()
"#;
    let try_src = r#"use
  llm.reason

task risky
  gives Text
  do
    x = 1 / 0
    give "no"

task fallback
  gives Text
  do
    say "block-ran"
    r = reason "seal probe"
    c = exec "echo hi"
    give c

fn main
  say try risky() or fallback()
"#;
    for (with_if_fails, src) in [(true, if_fails_src), (false, try_src)] {
        let owner = RunOwner::new();
        let mut registry = ProviderRegistry::new("mock");
        registry.register(
            "mock",
            Arc::new(SealOnCompleteProvider {
                name: "mock".to_string(),
                caps: ProviderCapabilities::default(),
                owner: owner.clone(),
            }),
        );
        let tracer = Tracer::with_capture();
        let program = forge::parser::parse(src).expect("parse");
        let executor = TaskExecutor::new(program, Arc::new(registry), Some(tracer.clone()))
            .with_stdout_echo(false)
            .with_run_owner(owner);
        let result = executor.run().await;
        assert!(
            matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "exec refused: the run is stopping"),
            "if_fails={with_if_fails}: {result:?}"
        );
        assert_eq!(executor.outputs(), vec!["block-ran"]);
        if with_if_fails {
            let log = tracer.captured_log();
            assert!(
                log.iter().any(|(name, frame)| name == "task_return"
                    && frame["task"] == "risky"
                    && frame["success"] == false
                    && frame.get("handled_by").is_none()),
                "a block that fails on a stopped run must not mark the task handled: {log:?}"
            );
            assert!(
                !log.iter()
                    .any(|(_, frame)| frame["handled_by"] == "if_fails"),
                "a block that fails on a stopped run must not emit a handled frame: {log:?}"
            );
        }
    }
}

#[tokio::test]
async fn flow_stage_calls_task_whose_if_fails_handles() {
    let src = r#"task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "recovered"

flow pipeline
  gives Text
  stage run
    r = risky()
    give r

fn main
  say pipeline()
"#;
    let (result, outputs) = run(src).await;
    result.expect("flow stage recovers");
    assert_eq!(outputs, vec!["recovered"]);
}

#[tokio::test]
async fn agent_handler_calls_task_whose_if_fails_handles() {
    let src = r#"task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "recovered"

agent worker
  on start
    say risky()
"#;
    let program = forge::parser::parse(src).expect("parse");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            forge::ast::TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("no agent");
    let agent = AgentProcess::new(
        agent_decl,
        None,
        mock_registry(),
        Some(Tracer::counting()),
        program,
        None,
        None,
        None,
    );
    agent
        .dispatch("start", HashMap::new())
        .await
        .expect("handler must run");
    assert_eq!(agent.outputs(), vec!["recovered"]);
}

#[tokio::test]
async fn pool_worker_task_recovers_with_if_fails() {
    let src = r#"task Worker
  needs input: Text
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "pool:{input}"

pool workers
  workers: Worker * 1
  strategy: fastest
  timeout: 10s

fn main
  say workers.send("run", "work")
"#;
    let (result, outputs) = run(src).await;
    result.expect("pool worker recovers");
    assert_eq!(outputs, vec!["pool:work"]);
}

#[tokio::test]
async fn test_replay_runs_if_fails_and_preserves_effects() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("replay_if_fails.forge");
    std::fs::write(
        &program,
        r#"use
  llm.reason

task risky
  gives Text
  do
    r = reason "record recover"
    when r.sure -> say "body"
    x = 1 / 0
    give "value {x}"
  if fails
    give "recovered"

fn main
  say risky()
"#,
    )
    .unwrap();

    let recorded = clean_cmd(dir.path(), None)
        .arg("run")
        .arg(&program)
        .arg("--record")
        .env("FORGE_MOCK", "1")
        .output()
        .await
        .expect("record run");
    assert!(
        recorded.status.success(),
        "record failed: {}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&recorded.stdout),
        "body\nrecovered\n"
    );
    assert!(program.with_extension("forge.fixtures.json").exists());

    let replayed = clean_cmd(dir.path(), None)
        .args(["test"])
        .arg(&program)
        .output()
        .await
        .expect("test replay");
    assert!(
        replayed.status.success(),
        "replay failed: {}",
        String::from_utf8_lossy(&replayed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&replayed.stdout),
        "body\nrecovered\n"
    );
}

#[tokio::test]
async fn built_program_behaves_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("built_if_fails.forge");
    std::fs::write(&program, ISSUE_PROGRAM).unwrap();
    let config = mock_config(dir.path());
    let target = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target).unwrap();
    let output_bin = dir.path().join("bin").join("built_if_fails");

    let built = clean_cmd(dir.path(), Some(&config))
        .args(["build", "--json", "-o"])
        .arg(&output_bin)
        .arg(&program)
        .env("CARGO_TARGET_DIR", &target)
        .output()
        .await
        .expect("forge build");
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let envelope: serde_json::Value = serde_json::from_slice(&built.stdout).expect("json");
    let binary = std::path::PathBuf::from(
        envelope["data"]["binary_path"]
            .as_str()
            .expect("binary_path"),
    );
    assert!(
        binary.exists(),
        "built binary missing: {}",
        binary.display()
    );

    let output = tokio::process::Command::new(&binary)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_OUTPUT")
        .output()
        .await
        .expect("run built binary");
    assert!(
        output.status.success(),
        "built binary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["trying", "recovering", "result: recovered"]);
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn serve_endpoint_calls_task_whose_if_fails_handles() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("server.forge");
    std::fs::write(
        &program,
        r#"#! boundary: server

task risky
  gives Text
  do
    x = 1 / 0
    give "no"
  if fails
    give "recovered"

endpoint status() -> Text
  give risky()
"#,
    )
    .unwrap();
    let config = mock_config(dir.path());
    let port = free_port();
    let mut child = clean_cmd(dir.path(), Some(&config))
        .args(["serve"])
        .arg(&program)
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn forge serve");
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(15)).await;

    let response = reqwest::get(format!("http://127.0.0.1:{port}/status"))
        .await
        .expect("request endpoint");
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "recovered");

    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn trace_records_error_kind_without_error_text_for_if_fails() {
    // The trace carries the failure kind and handler, not the error text,
    // which can carry prompts, output or secrets.
    let src = r#"use
  llm.reason

task risky
  gives Text
  do
    r = reason "probe"
    give r
  if fails
    give "recovered"

fn main
  say risky()
"#;
    let tracer = Tracer::with_capture();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FailingProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
        }),
    );
    let program = forge::parser::parse(src).expect("parse");
    let executor = TaskExecutor::new(program, Arc::new(registry), Some(tracer.clone()))
        .with_stdout_echo(false);
    executor.run().await.expect("if fails recovers");
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, frame)| {
            name == "task_return"
                && frame["handled_by"] == "if_fails"
                && frame["error_kind"] == "llm_error"
        }),
        "{log:?}"
    );
    assert!(
        !format!("{log:?}").contains("provider unreachable"),
        "raw error text must stay out of the trace: {log:?}"
    );
}
