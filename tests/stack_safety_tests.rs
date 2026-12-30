// #821: deep expressions and recursion must fail cleanly, never abort the process.

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::parser::{self, MAX_NESTING_DEPTH};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor, MAX_CALL_DEPTH};
use forge::runtime::http_server::ForgeServer;
use std::collections::HashMap;
use std::sync::Arc;

fn mock_registry() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config()).expect("mock registry"),
    )
}

async fn run_program(source: &str) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    let program = parser::parse(source).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_source(source.to_string());
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result, outputs)
}

async fn spawn_server(source: &str) -> String {
    let program = parser::parse(source).expect("parse failed");
    let executor =
        TaskExecutor::new(program, mock_registry(), None).with_source(source.to_string());
    let server = ForgeServer::new(executor, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        server
            .run_on_listener(listener)
            .await
            .expect("server failed");
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    format!("http://127.0.0.1:{port}")
}

fn assert_call_depth_error(err: &RuntimeError, function: &str, line: usize) {
    match err {
        RuntimeError::CallDepthExceeded {
            function: got,
            limit,
            location,
        } => {
            assert_eq!(got, function);
            assert_eq!(*limit, MAX_CALL_DEPTH);
            assert!(
                location.starts_with(&format!("line {line}, column ")),
                "location: {location}"
            );
        }
        other => panic!("expected call depth error for `{function}`, got: {other:?}"),
    }
}

fn pure_recursion_source(n: usize) -> String {
    format!(
        "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nfn main\n  say f({n})\n"
    )
}

fn task_recursion_source(n: usize) -> String {
    format!(
        "task f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nfn main\n  say f({n})\n"
    )
}

fn flow_recursion_source(n: usize) -> String {
    format!(
        "flow f\n  needs n: Number\n  gives Number\n\n  stage s\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nfn main\n  say f({n})\n"
    )
}

fn mutual_recursion_source(n: usize) -> String {
    format!(
        "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give g(n - 1)\n\npure g\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nfn main\n  say f({n})\n"
    )
}

fn long_sum_program(terms: usize) -> String {
    format!("fn main\n  x = {}\n  say x\n", vec!["1"; terms].join(" + "))
}

#[test]
fn nested_parentheses_beyond_the_limit_are_a_parse_diagnostic() {
    let depth = MAX_NESTING_DEPTH + 1;
    let source = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let err = parser::parse(&source).expect_err("nesting past the limit must fail");
    let diag = err.to_diagnostic("nested.forge");
    assert_eq!(diag.code, "E001");
    assert!(
        diag.message.contains("maximum depth"),
        "diagnostic: {}",
        diag.message
    );
    assert!(diag.span.start > 0, "diagnostic must carry a location");
}

#[test]
fn nesting_at_the_limit_still_parses() {
    let depth = MAX_NESTING_DEPTH;
    let source = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    parser::parse(&source).expect("nesting at the limit must parse");
}

#[tokio::test]
async fn nesting_at_the_limit_runs_with_a_grown_stack() {
    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::TaskExecutor;

    let depth = MAX_NESTING_DEPTH;
    let source = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let program = parser::parse(&source).expect("nesting at the limit must parse");
    let registry = Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config()).expect("mock registry"),
    );
    let executor = TaskExecutor::new(program, registry, None).with_stdout_echo(false);
    executor.run().await.expect("nested expression must run");
    assert_eq!(executor.outputs(), vec!["1".to_string()]);
}

#[test]
fn nested_calls_and_arrays_beyond_the_limit_are_diagnostics() {
    let depth = MAX_NESTING_DEPTH + 1;
    let calls = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "f(".repeat(depth),
        ")".repeat(depth)
    );
    let err = parser::parse(&calls).expect_err("nested calls past the limit must fail");
    assert_eq!(err.to_diagnostic("calls.forge").code, "E001");

    let arrays = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "[".repeat(depth),
        "]".repeat(depth)
    );
    let err = parser::parse(&arrays).expect_err("nested arrays past the limit must fail");
    assert_eq!(err.to_diagnostic("arrays.forge").code, "E001");
}

#[test]
fn ten_thousand_term_expression_parses_clones_checks_and_costs() {
    let source = long_sum_program(10_000);
    let program = parser::parse(&source).expect("10k-term expression must parse");
    let cloned = program.clone();
    drop(cloned);

    let diags = forge::checker::check_all(&program, "long.forge");
    assert!(
        diags
            .iter()
            .all(|d| !matches!(d.kind, forge::diagnostic::DiagnosticKind::Error)),
        "unexpected checker errors: {diags:?}"
    );
    forge::resolver::CheckContext::new("long.forge")
        .check(&program)
        .expect("resolver must accept the chain");
    let boundary = forge::checker::boundary_checker::check(&[(&program, "long.forge")]);
    assert!(boundary.is_empty(), "boundary diagnostics: {boundary:?}");
    let cost = forge::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config());
    assert_eq!(cost.total_cost_usd, 0.0);
    drop(program);
}

#[tokio::test]
async fn ten_thousand_term_expression_runs() {
    let source = long_sum_program(10_000);
    let program = parser::parse(&source).expect("10k-term expression must parse");
    let executor = TaskExecutor::new(program, mock_registry(), None).with_stdout_echo(false);
    executor.run().await.expect("long expression must run");
    assert_eq!(executor.outputs(), vec!["10000".to_string()]);
}

#[test]
fn cli_check_run_and_cost_accept_ten_thousand_terms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("long.forge");
    std::fs::write(&file, long_sum_program(10_000)).expect("write source");

    let forge = env!("CARGO_BIN_EXE_forge");
    for command in ["check", "run", "cost"] {
        let output = std::process::Command::new(forge)
            .args([command, file.to_str().unwrap()])
            .env("FORGE_MOCK", "1")
            .output()
            .unwrap_or_else(|e| panic!("run forge {command}: {e}"));
        assert!(
            output.status.success(),
            "forge {command} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if command == "run" {
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("10000"),
                "run output: {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
}

#[tokio::test]
async fn pure_recursion_stops_at_the_call_depth_limit() {
    let (result, outputs) = run_program(&pure_recursion_source(MAX_CALL_DEPTH - 1)).await;
    result.expect("depth limit - 1 must succeed");
    assert_eq!(outputs, vec![(MAX_CALL_DEPTH - 1).to_string()]);

    let (result, _) = run_program(&pure_recursion_source(MAX_CALL_DEPTH)).await;
    let err = result.expect_err("depth limit must fail");
    assert_call_depth_error(&err, "f", 7);
}

#[tokio::test]
async fn task_recursion_stops_at_the_call_depth_limit() {
    let (result, outputs) = run_program(&task_recursion_source(MAX_CALL_DEPTH - 1)).await;
    result.expect("depth limit - 1 must succeed");
    assert_eq!(outputs, vec![(MAX_CALL_DEPTH - 1).to_string()]);

    let (result, _) = run_program(&task_recursion_source(MAX_CALL_DEPTH)).await;
    let err = result.expect_err("depth limit must fail");
    assert_call_depth_error(&err, "f", 7);
}

#[tokio::test]
async fn flow_recursion_stops_at_the_call_depth_limit() {
    let (result, outputs) = run_program(&flow_recursion_source(MAX_CALL_DEPTH - 1)).await;
    result.expect("depth limit - 1 must succeed");
    assert_eq!(outputs, vec![(MAX_CALL_DEPTH - 1).to_string()]);

    let (result, _) = run_program(&flow_recursion_source(MAX_CALL_DEPTH)).await;
    let err = result.expect_err("depth limit must fail");
    assert_call_depth_error(&err, "f", 8);
}

#[tokio::test]
async fn mutual_recursion_stops_at_the_call_depth_limit() {
    let (result, outputs) = run_program(&mutual_recursion_source(MAX_CALL_DEPTH - 1)).await;
    result.expect("depth limit - 1 must succeed");
    assert_eq!(outputs, vec!["249"]);

    let (result, _) = run_program(&mutual_recursion_source(MAX_CALL_DEPTH)).await;
    let err = result.expect_err("depth limit must fail");
    assert_call_depth_error(&err, "f", 15);
}

#[tokio::test]
async fn parallel_flow_stages_carry_the_call_depth() {
    let source = |n: usize| {
        format!(
            "pure count\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + count(n - 1)\n\nflow par\n  needs n: Number\n  gives Number\n\n  stage a\n    give count(n)\n\n  stage b\n    give count(n)\n\nfn main\n  say par({n})\n"
        )
    };
    let (result, outputs) = run_program(&source(MAX_CALL_DEPTH - 2)).await;
    result.expect("depth limit - 2 must succeed");
    assert_eq!(outputs, vec![(MAX_CALL_DEPTH - 2).to_string()]);

    let (result, _) = run_program(&source(MAX_CALL_DEPTH - 1)).await;
    let err = result.expect_err("flow call + recursive stage must fail at the limit");
    match &err {
        RuntimeError::CallDepthExceeded {
            function,
            limit,
            location,
        } => {
            assert_eq!(function, "count");
            assert_eq!(*limit, MAX_CALL_DEPTH);
            assert!(location.starts_with("line "), "location: {location}");
        }
        other => panic!("expected call depth error, got: {other:?}"),
    }
}

#[tokio::test]
async fn pool_workers_inherit_the_call_depth() {
    let source = |n: usize| {
        format!(
            "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\ntask Worker\n  needs n: Number\n  gives Number\n  do\n    give f(n)\n\npool p\n  workers: Worker * 1\n  strategy: all\n  timeout: 5s\n\nfn main\n  say p.send(\"work\", {n})\n"
        )
    };
    let (result, outputs) = run_program(&source(MAX_CALL_DEPTH - 2)).await;
    result.expect("pool worker chain below the limit must succeed");
    assert_eq!(outputs, vec![format!("[{}]", MAX_CALL_DEPTH - 2)]);

    let (result, _) = run_program(&source(MAX_CALL_DEPTH - 1)).await;
    let err = result.expect_err("pool worker chain past the limit must fail");
    assert_call_depth_error(&err, "f", 7);
}

#[tokio::test]
async fn try_or_catches_the_call_depth_error() {
    let source = "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nfn main\n  x = try f(100000) or 42\n  say x\n";
    let (result, outputs) = run_program(source).await;
    result.expect("try ... or must catch the depth error");
    assert_eq!(outputs, vec!["42".to_string()]);
}

#[tokio::test]
async fn agent_handler_recovers_after_going_too_deep() {
    use forge::runtime::agent::AgentProcess;

    let source = "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nagent worker\n  on go(n: Number)\n    x = f(n)\n    say x\n";
    let program = parser::parse(source).expect("parse failed");
    let decl = forge::compose::find_agent(&program, Some("worker")).expect("agent declaration");
    let agent = AgentProcess::new(decl, None, mock_registry(), None, program, None, None, None)
        .with_source(source.to_string());

    let mut params = HashMap::new();
    params.insert(
        "n".to_string(),
        ConfidentValue::deterministic(Value::Number(100000.0)),
    );
    let err = agent
        .dispatch("go", params)
        .await
        .expect_err("handler must report the depth error");
    match err {
        RuntimeError::CallDepthExceeded {
            function, limit, ..
        } => {
            assert_eq!(function, "f");
            assert_eq!(limit, MAX_CALL_DEPTH);
        }
        other => panic!("expected call depth error, got: {other:?}"),
    }

    let mut params = HashMap::new();
    params.insert(
        "n".to_string(),
        ConfidentValue::deterministic(Value::Number(2.0)),
    );
    let result = agent
        .dispatch("go", params)
        .await
        .expect("agent handler must recover after the depth error");
    assert!(result.is_none());
    assert_eq!(agent.outputs(), vec!["2".to_string()]);
}

#[tokio::test]
async fn serve_answers_the_next_request_after_one_went_too_deep() {
    let source = "#! boundary: server\n\npure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n\nendpoint boom() -> Text\n  x = f(100000)\n  give \"never\"\n\nendpoint ping() -> Text\n  give \"pong\"\n";
    let base = spawn_server(source).await;

    let failed = reqwest::get(format!("{base}/boom"))
        .await
        .expect("request failed");
    assert_eq!(failed.status(), 500);
    let body = failed.text().await.unwrap();
    assert!(
        body.contains("call depth limit") && body.contains("'f'"),
        "body: {body}"
    );

    let deep_json = format!("{}1{}", "[".repeat(500), "]".repeat(500));
    let bad = reqwest::Client::new()
        .post(format!("{base}/ping"))
        .header("content-type", "application/json")
        .body(deep_json)
        .send()
        .await
        .expect("nested JSON request failed");
    assert_eq!(bad.status(), 400);

    let ok = reqwest::get(format!("{base}/ping"))
        .await
        .expect("second request failed");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.text().await.unwrap(), "pong");
}

#[tokio::test]
async fn endpoint_task_pure_for_loop_answers_without_a_stack_bump() {
    let source = r#"#! boundary: server

type Row
  hash: Text
  message: Text
  author: Text
  age: Text

pure parse
  needs raw: Text
  gives Row[]
  do
    rows = []
    for line in raw.split("\n")
      parts = line.split("\t")
      rows = rows + [Row(hash: parts[0], message: parts[1], author: parts[2], age: parts[3])]
    give rows

task load
  gives Row[]
  do
    result = command ["sh", "-c", "printf 'h\tm\ta\tx\n'"]
    when result.sure -> give parse(result.stdout)
    else -> give []

endpoint rows() -> Row[]
  give load()
"#;
    let base = spawn_server(source).await;
    let resp = reqwest::get(format!("{base}/rows"))
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("\"hash\":\"h\"") && body.contains("\"message\":\"m\""),
        "body: {body}"
    );
}
