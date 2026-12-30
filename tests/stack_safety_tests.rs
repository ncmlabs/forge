// #821: deep expressions and recursion must fail cleanly, never abort the process.

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::parser::{self, MAX_NESTING_DEPTH, MAX_POSTFIX_OPS};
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
                location.starts_with(&format!(" at line {line}, column ")),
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
            assert!(location.starts_with(" at line "), "location: {location}");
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

fn postfix_program(base: &str, op: &str, count: usize) -> String {
    format!("fn main\n  x = {}{}\n  say x\n", base, op.repeat(count))
}

fn assert_parse_e001(source: &str, needle: &str) {
    let err = parser::parse(source).expect_err("must be a parse error, not an abort");
    let diag = err.to_diagnostic("postfix.forge");
    assert_eq!(diag.code, "E001", "diagnostic: {diag:?}");
    assert!(
        diag.message.contains(needle),
        "diagnostic: {}",
        diag.message
    );
    assert!(
        diag.span.start > 0,
        "diagnostic must carry a location: {diag:?}"
    );
}

#[test]
fn postfix_chain_at_the_limit_parses_and_over_it_is_e001() {
    // Measured: 1024 ops still check, 2000 abort (exit 134) in a debug
    // build; MAX_POSTFIX_OPS sits well inside that.
    assert_eq!(MAX_POSTFIX_OPS, 256);
    for (base, op) in [("\"a\"", ".trim()"), ("\"x\"", ".len"), ("[1]", "[0]")] {
        parser::parse(&postfix_program(base, op, MAX_POSTFIX_OPS))
            .unwrap_or_else(|e| panic!("{op} x{MAX_POSTFIX_OPS} must parse: {e}"));
        assert_parse_e001(
            &postfix_program(base, op, MAX_POSTFIX_OPS + 1),
            "postfix chain",
        );
        assert_parse_e001(&postfix_program(base, op, 2000), "postfix chain");
    }
}

#[tokio::test]
async fn postfix_chain_at_the_limit_runs() {
    let (result, outputs) =
        run_program(&postfix_program("\"a\"", ".trim()", MAX_POSTFIX_OPS)).await;
    result.expect("postfix chain at the limit must run");
    assert_eq!(outputs, vec!["a".to_string()]);
}

#[test]
fn cli_check_run_and_cost_reject_long_postfix_chains_without_aborting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("postfix.forge");
    std::fs::write(&file, postfix_program("\"a\"", ".trim()", 2000)).expect("write source");
    let forge = env!("CARGO_BIN_EXE_forge");
    for command in ["check", "run", "cost"] {
        let output = std::process::Command::new(forge)
            .args([command, file.to_str().unwrap()])
            .env("FORGE_MOCK", "1")
            .output()
            .unwrap_or_else(|e| panic!("run forge {command}: {e}"));
        assert_ne!(output.status.code(), Some(134), "forge {command} aborted");
        assert!(
            !output.status.success(),
            "forge {command} must reject the chain: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            text.contains("postfix chain exceeds"),
            "forge {command} diagnostic: {text}"
        );
    }
}

fn assert_checks_cleanly(source: &str) {
    let program = parser::parse(source).expect("must parse without aborting");
    let diags = forge::checker::check_all(&program, "audit.forge");
    assert!(
        diags
            .iter()
            .all(|d| !matches!(d.kind, forge::diagnostic::DiagnosticKind::Error)),
        "unexpected checker errors: {diags:?}"
    );
    drop(program);
}

#[test]
fn ten_thousand_repetitions_of_flat_forms_check_without_aborting() {
    let n = 10_000;
    // else-if chain: built as a flat Vec of arms.
    assert_checks_cleanly(&format!(
        "fn main\n  x = 1\n  if x == 1\n      say 1\n{}    else\n      say 0\n",
        (2..=n)
            .map(|i| format!("    else if x == {i}\n      say {i}\n"))
            .collect::<String>()
    ));
    // `>>` chain: built as a flat Vec.
    assert_checks_cleanly(&format!(
        "pure f\n  gives Number\n  do\n    give 1\n\nfn main\n  x = {}\n  say x\n",
        vec!["f()"; n].join(" >> ")
    ));
    // Long array literal.
    assert_checks_cleanly(&format!(
        "fn main\n  x = [{}]\n  say x.len\n",
        vec!["1"; n].join(", ")
    ));
    // Long argument list.
    assert_checks_cleanly(&format!(
        "pure g\n  needs a: Number\n  gives Number\n  do\n    give a\n\nfn main\n  x = g({})\n  say x\n",
        vec!["1"; n].join(", ")
    ));
    // Template with many parts.
    assert_checks_cleanly(&format!(
        "fn main\n  x = \"{}\"\n  say x\n",
        "{1} ".repeat(n)
    ));
    // Many statements.
    assert_checks_cleanly(&format!(
        "fn main\n{}  say x0\n",
        (0..n)
            .map(|i| format!("  x{i} = {i}\n"))
            .collect::<String>()
    ));
    // Match with many binding arms (was quadratic in command_gate join).
    assert_checks_cleanly(&format!(
        "fn main\n  match 1\n{}      _ -> say 0\n",
        (0..n)
            .map(|i| format!("      v{i} -> say {i}\n"))
            .collect::<String>()
    ));
}

#[test]
fn ten_thousand_try_or_chain_is_a_parse_diagnostic_not_an_abort() {
    // `try ... or` nests on the right; pest's own stack limit turns the
    // 10 000-deep chain into an E001 before any AST walk recurses into it.
    assert_parse_e001(
        &format!("fn main\n  x = {}42\n  say x\n", "try 1 or ".repeat(10_000)),
        "stack limit",
    );
}

#[tokio::test]
async fn short_try_or_chain_still_runs() {
    let (result, outputs) = run_program("fn main\n  x = try 1 or try 2 or 42\n  say x\n").await;
    result.expect("short try chain must run");
    assert_eq!(outputs, vec!["1".to_string()]);
}

#[tokio::test]
async fn deepest_grammatical_nesting_still_runs() {
    // The grammar caps statement nesting at i4 (two levels of if/for), so
    // there is no unbounded nesting form left to abort on.
    for source in [
        "fn main\n  if true\n      for i in [7]\n        say i\n",
        "fn main\n  for i in [7]\n      if true\n        say i\n",
        "fn main\n  if true\n      match 7\n        _ -> say 7\n",
    ] {
        let (result, outputs) = run_program(source).await;
        result.unwrap_or_else(|e| panic!("{source} must run: {e}"));
        assert_eq!(outputs, vec!["7".to_string()]);
    }
}

#[test]
fn cli_parse_prints_a_flat_binop_chain_without_aborting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("long.forge");
    std::fs::write(&file, long_sum_program(10_000)).expect("write source");
    let start = std::time::Instant::now();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["parse", file.to_str().unwrap()])
        .output()
        .expect("run forge parse");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(20),
        "parse took {:?}",
        start.elapsed()
    );
    assert!(
        output.status.success(),
        "forge parse failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("BinOpChain"),
        "flat chain missing from: {}",
        &stdout[..stdout.len().min(200)]
    );
}

#[tokio::test]
async fn parenthesized_and_fan_out_forms_run() {
    for (source, expected) in [
        ("fn main\n  x = (42)\n  say x\n", "42"),
        ("fn main\n  x = (\"ab\").len\n  say x\n", "2"),
        ("fn main\n  x = (\"a\".trim() | \"b\")\n  say x\n", "[a, b]"),
        ("fn main\n  x = ((42) | 1)\n  say x\n", "[42, 1]"),
    ] {
        let (result, outputs) = run_program(source).await;
        result.unwrap_or_else(|e| panic!("{source} must run: {e}"));
        assert_eq!(outputs, vec![expected.to_string()], "{source}");
    }
}

#[tokio::test]
async fn call_depth_location_names_the_file_and_its_local_line_in_two_files() {
    // Generated programs embed several sources; the recursive call lives in
    // the second file. Its location must be that file's own line/column,
    // not a byte range into the "\n"-joined text.
    let sources: [(&str, &str); 2] = [
        ("main.forge", "fn main\n  say f(600)\n"),
        (
            "lib.forge",
            "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n",
        ),
    ];
    let program =
        forge::compose::parse_and_merge_sources(&sources).expect("two-file program must merge");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_sources(&sources);
    let err = executor
        .run()
        .await
        .expect_err("recursion must hit the depth limit");
    match err {
        RuntimeError::CallDepthExceeded {
            function, location, ..
        } => {
            assert_eq!(function, "f");
            assert_eq!(
                location, " at lib.forge: line 7, column 14",
                "location: {location}"
            );
        }
        other => panic!("expected call depth error, got: {other}"),
    }
}

const LIB_FORGE: &str =
    "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n";

fn assert_depth_location(err: &RuntimeError, expected: &str) {
    match err {
        RuntimeError::CallDepthExceeded {
            function, location, ..
        } => {
            assert_eq!(function, "f");
            assert_eq!(location, expected, "location: {location}");
        }
        other => panic!("expected call depth error, got: {other:?}"),
    }
}

/// Run a merged multi-file program with `with_sources`, returning the error.
async fn run_sources(sources: &[(&str, &str)]) -> RuntimeError {
    let program = forge::compose::parse_and_merge_sources(sources).expect("program must merge");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_sources(sources);
    executor
        .run()
        .await
        .expect_err("recursion must hit the depth limit")
}

#[tokio::test]
async fn call_depth_location_names_file_with_empty_file_between() {
    // A first file with a few lines and an empty file in between: the bases
    // must still land in lib.forge (an empty first file used to shift every
    // later base past the end of the joined text and panic).
    let sources: [(&str, &str); 3] = [
        ("entry.forge", "# entry\n\nfn main\n  say f(600)\n"),
        ("empty.forge", ""),
        ("lib.forge", LIB_FORGE),
    ];
    assert_depth_location(
        &run_sources(&sources).await,
        " at lib.forge: line 7, column 14",
    );
}

#[tokio::test]
async fn call_depth_location_names_file_for_spawned_agent() {
    let sources: [(&str, &str); 3] = [
        (
            "entry.forge",
            "fn main\n  spawn worker as \"child\"\n\nagent worker\n  on start\n    x = f(600)\n    say x\n",
        ),
        ("empty.forge", ""),
        ("lib.forge", LIB_FORGE),
    ];
    assert_depth_location(
        &run_sources(&sources).await,
        " at lib.forge: line 7, column 14",
    );
}

#[tokio::test]
async fn call_depth_location_names_file_for_pool_worker() {
    let sources: [(&str, &str); 3] = [
        (
            "entry.forge",
            "task Worker\n  needs n: Number\n  gives Number\n  do\n    give f(n)\n\npool p\n  workers: Worker * 1\n  strategy: all\n  timeout: 5s\n\nfn main\n  say p.send(\"work\", 600)\n",
        ),
        ("empty.forge", ""),
        ("lib.forge", LIB_FORGE),
    ];
    assert_depth_location(
        &run_sources(&sources).await,
        " at lib.forge: line 7, column 14",
    );
}

#[tokio::test]
async fn call_depth_location_without_source_names_the_function_only() {
    let program = parser::parse(&pure_recursion_source(600)).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None).with_stdout_echo(false);
    let err = executor
        .run()
        .await
        .expect_err("recursion must hit the depth limit");
    match &err {
        RuntimeError::CallDepthExceeded {
            function, location, ..
        } => {
            assert_eq!(function, "f");
            assert!(location.is_empty(), "location: {location:?}");
        }
        other => panic!("expected call depth error, got: {other}"),
    }
    assert!(!err.to_string().contains("byte"), "error: {err}");
}
