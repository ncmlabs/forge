// FORGE pool executor integration tests — issue #12

use std::sync::Arc;

use forge::ast::*;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::pool::PoolExecutor;
use forge::tracer::Tracer;
use forge::types::ConfidenceSource;

// ── Helpers ──────────────────────────────────────────────────────────────────

fn spanned<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

fn mock_registry_with_sequence(responses: Vec<String>) -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_responses_sequence(responses);
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn mock_registry_default(response: &str) -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default(response);
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn text_param(name: &str) -> Spanned<Param> {
    spanned(Param {
        name: name.to_string(),
        type_name: spanned(TypeName::Text),
    })
}

fn output_text() -> Spanned<OutputType> {
    spanned(OutputType {
        types: vec![spanned(TypeName::Text)],
    })
}

fn str_expr(s: &str) -> Spanned<Expr> {
    spanned(Expr::Template(vec![spanned(TemplatePart::Text(
        s.to_string(),
    ))]))
}

/// Build a simple task that uses `reason` on the input and gives the result.
fn reason_task(name: &str) -> Spanned<TopLevel> {
    spanned(TopLevel::Task(TaskDecl {
        name: spanned(name.to_string()),
        needs: vec![text_param("input")],
        gives: Some(output_text()),
        body: spanned(TaskBody::Do(vec![
            // result = reason "{input}"
            spanned(Stmt::Bind(
                spanned("result".to_string()),
                spanned(Expr::Reason(ReasonExpr {
                    prompt: Box::new(spanned(Expr::Template(vec![spanned(
                        TemplatePart::Interp(Box::new(spanned(Expr::Ident("input".to_string())))),
                    )]))),
                    phase: None,
                })),
            )),
            // give result
            spanned(Stmt::Give(
                spanned(Expr::Ident("result".to_string())),
                vec![],
            )),
        ])),
        if_fails: None,
    }))
}

/// Build a simple fallback task that returns a fixed string.
fn fallback_task(name: &str) -> Spanned<TopLevel> {
    spanned(TopLevel::Task(TaskDecl {
        name: spanned(name.to_string()),
        needs: vec![text_param("input")],
        gives: Some(output_text()),
        body: spanned(TaskBody::Is(Box::new(str_expr("fallback result")))),
        if_fails: None,
    }))
}

fn pool_decl_node(
    name: &str,
    worker_type: &str,
    count: f64,
    strategy: PoolStrategy,
    timeout: Option<Duration>,
    fallback: Option<&str>,
) -> PoolDecl {
    PoolDecl {
        name: spanned(name.to_string()),
        worker_type: spanned(worker_type.to_string()),
        worker_count: spanned(count),
        strategy: spanned(strategy),
        timeout: timeout.map(spanned),
        fallback: fallback.map(|f| spanned(f.to_string())),
    }
}

fn program_with(items: Vec<Spanned<TopLevel>>) -> Program {
    Program {
        boundary: None,
        items,
    }
}

fn text_arg(s: &str) -> ConfidentValue {
    ConfidentValue::deterministic(Value::Text(s.to_string()))
}

fn failing_worker_program(strategy: &str, workers: usize) -> String {
    format!(
        r#"task worker
  needs s: Text
  gives Number
  do
    answer = reason "{{s}}"
    give text.to_number(answer)

pool workers
  workers: worker * {workers}
  strategy: {strategy}

fn main
  give workers.send("go", "bad")
"#
    )
}

async fn run_pool_program(
    source: &str,
    registry: Arc<ProviderRegistry>,
    tracer: Option<Tracer>,
) -> Result<ConfidentValue, RuntimeError> {
    let program = forge::parser::parse(source).expect("pool program parses");
    TaskExecutor::new(program, registry, tracer)
        .with_stdout_echo(false)
        .run()
        .await
}

// ── Fastest strategy ─────────────────────────────────────────────────────────

#[tokio::test]
async fn fastest_returns_result() {
    let registry = mock_registry_with_sequence(vec![
        "answer one".to_string(),
        "answer two".to_string(),
        "answer three".to_string(),
    ]);

    let task = reason_task("checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node("pool", "checker", 3.0, PoolStrategy::Fastest, None, None);

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool
        .send("check", vec![text_arg("test input")])
        .await
        .unwrap();

    assert!(matches!(result.value, Value::Text(_)));
}

#[tokio::test]
async fn fastest_unknown_worker_type_errors() {
    let registry = mock_registry_default("response");
    let program = program_with(vec![]);
    let decl = pool_decl_node(
        "pool",
        "missing_task",
        3.0,
        PoolStrategy::Fastest,
        None,
        None,
    );

    let result = PoolExecutor::new(decl, &program, registry, None);
    assert!(result.is_err());
}

#[tokio::test]
async fn fastest_all_failed_names_worker_error() {
    let err = run_pool_program(
        &failing_worker_program("fastest", 2),
        mock_registry_default("bad"),
        None,
    )
    .await
    .expect_err("all workers must fail the pool");
    assert_eq!(
        err.to_string(),
        "pool error: pool 'workers': all workers failed: flow error: text.to_number: 'bad' is not a number"
    );
}

// ── All strategy ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn all_strategy_collects_results() {
    let registry = mock_registry_with_sequence(vec![
        "result a".to_string(),
        "result b".to_string(),
        "result c".to_string(),
    ]);

    let task = reason_task("worker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node("pool", "worker", 3.0, PoolStrategy::All, None, None);

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("run", vec![text_arg("input")]).await.unwrap();

    match &result.value {
        Value::Array(items) => {
            assert_eq!(items.len(), 3);
            for item in items {
                assert!(matches!(item.value, Value::Text(_)));
            }
        }
        other => panic!("expected Array, got {:?}", other),
    }
}

#[tokio::test]
async fn all_failed_keeps_worker_error() {
    let err = run_pool_program(
        &failing_worker_program("all", 2),
        mock_registry_default("bad"),
        None,
    )
    .await
    .expect_err("all workers must fail the pool");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("text.to_number: 'bad' is not a number")),
        "unexpected error: {err:?}"
    );
}

// ── Majority strategy ────────────────────────────────────────────────────────

#[tokio::test]
async fn majority_finds_consensus() {
    // 2 out of 3 agree
    let registry = mock_registry_with_sequence(vec![
        "yes it is true".to_string(),
        "yes it is true".to_string(),
        "no it is false".to_string(),
    ]);

    let task = reason_task("checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node("pool", "checker", 3.0, PoolStrategy::Majority, None, None);

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("check", vec![text_arg("claim")]).await.unwrap();

    // Should return consensus answer
    assert!(matches!(result.value, Value::Text(ref s) if s.contains("yes")));
    // Source should be ConsensusAgreement
    assert!(matches!(
        result.source,
        ConfidenceSource::ConsensusAgreement(_)
    ));
}

#[tokio::test]
async fn majority_no_consensus_returns_conflicted() {
    let registry = mock_registry_with_sequence(vec![
        "alpha".to_string(),
        "beta".to_string(),
        "gamma".to_string(),
    ]);

    let task = reason_task("checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node("pool", "checker", 3.0, PoolStrategy::Majority, None, None);

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("check", vec![text_arg("claim")]).await.unwrap();

    // With all different answers, agreement is 1/3 ≈ 0.33, which is < 0.6 → conflicted
    assert!(result.conflicted());
    assert!(matches!(result.source, ConfidenceSource::ConsensusAgreement(a) if a < 0.6));
}

#[tokio::test]
async fn majority_all_failed_names_worker_error() {
    let err = run_pool_program(
        &failing_worker_program("majority", 2),
        mock_registry_default("bad"),
        None,
    )
    .await
    .expect_err("all workers must fail the pool");
    assert_eq!(
        err.to_string(),
        "pool error: pool 'workers': all workers failed: flow error: text.to_number: 'bad' is not a number"
    );
}

#[tokio::test]
async fn majority_mixed_failure_and_success_keeps_result_and_traces_failure() {
    let tracer = Tracer::with_capture();
    let registry = mock_registry_with_sequence(vec!["bad".to_string(), "42".to_string()]);
    let result = run_pool_program(
        &failing_worker_program("majority", 2),
        registry,
        Some(tracer.clone()),
    )
    .await
    .expect("one successful worker must still resolve the pool");
    assert!(
        matches!(result.value, Value::Number(n) if n == 42.0),
        "expected the successful worker's Number(42), got {:?}",
        result.value
    );
    assert!(
        matches!(result.source, ConfidenceSource::ConsensusAgreement(a) if a > 0.99),
        "expected the single successful result's consensus, got {:?}",
        result.source
    );
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, value)| {
            name == "task_return" && value["task"] == "worker" && value["success"] == false
        }),
        "the failed worker must be traced: {log:?}"
    );
    assert!(
        !format!("{log:?}").contains("is not a number"),
        "error text can hold prompts or secrets and stays out of the trace: {log:?}"
    );
}

#[tokio::test]
async fn majority_disagreement_still_returns_value() {
    // Even with fallback declared, majority disagreement returns a conflicted value
    // (fallback is only for hard failures like all workers erroring or timeout)
    let registry = mock_registry_with_sequence(vec![
        "alpha".to_string(),
        "beta".to_string(),
        "gamma".to_string(),
    ]);

    let task = reason_task("checker");
    let fb = fallback_task("fallback_checker");
    let program = program_with(vec![task, fb]);
    let decl = pool_decl_node(
        "pool",
        "checker",
        3.0,
        PoolStrategy::Majority,
        None,
        Some("fallback_checker"),
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("check", vec![text_arg("claim")]).await.unwrap();

    // Returns a conflicted value, not the fallback
    assert!(result.conflicted());
}

// ── Quorum strategy ──────────────────────────────────────────────────────────

#[tokio::test]
async fn quorum_threshold_met() {
    // 3 workers, quorum(2) — 2 agree
    let registry = mock_registry_with_sequence(vec![
        "the answer is yes".to_string(),
        "the answer is yes".to_string(),
        "the answer is no".to_string(),
    ]);

    let task = reason_task("checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node(
        "pool",
        "checker",
        3.0,
        PoolStrategy::Quorum(2.0),
        None,
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("check", vec![text_arg("claim")]).await.unwrap();

    assert!(matches!(
        result.source,
        ConfidenceSource::ConsensusAgreement(_)
    ));
}

#[tokio::test]
async fn quorum_threshold_not_met() {
    // 3 workers, quorum(3) — all must agree but they don't
    let registry =
        mock_registry_with_sequence(vec!["yes".to_string(), "yes".to_string(), "no".to_string()]);

    let task = reason_task("checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node(
        "pool",
        "checker",
        3.0,
        PoolStrategy::Quorum(3.0),
        None,
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("check", vec![text_arg("claim")]).await;

    let err = result.expect_err("quorum of 3 must not be reached");
    assert_eq!(
        err.to_string(),
        "pool error: pool 'pool': quorum of 3 not reached"
    );
}

#[tokio::test]
async fn quorum_all_failed_names_worker_error() {
    let err = run_pool_program(
        &failing_worker_program("quorum(1)", 2),
        mock_registry_default("bad"),
        None,
    )
    .await
    .expect_err("all workers must fail the pool");
    assert_eq!(
        err.to_string(),
        "pool error: pool 'workers': all workers failed: flow error: text.to_number: 'bad' is not a number"
    );
}

// ── Timeout ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn timeout_does_not_interrupt_fast_workers() {
    // Mock responds instantly, generous timeout — should succeed
    let registry = mock_registry_default("quick response");

    let task = reason_task("worker");
    let program = program_with(vec![task]);
    let timeout = Duration {
        value: 5,
        unit: DurationUnit::Seconds,
    };
    let decl = pool_decl_node(
        "pool",
        "worker",
        2.0,
        PoolStrategy::Fastest,
        Some(timeout),
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("run", vec![text_arg("input")]).await.unwrap();

    assert!(matches!(result.value, Value::Text(_)));
}

// ── First(n) strategy ────────────────────────────────────────────────────────

#[tokio::test]
async fn first_n_returns_after_enough_workers() {
    let registry = mock_registry_with_sequence(vec![
        "fast answer".to_string(),
        "slow answer".to_string(),
        "slowest answer".to_string(),
    ]);

    let task = reason_task("worker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node("pool", "worker", 3.0, PoolStrategy::First(2.0), None, None);

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool.send("run", vec![text_arg("input")]).await.unwrap();

    assert!(matches!(result.value, Value::Text(_)));
}

#[tokio::test]
async fn first_all_failed_names_worker_error() {
    let err = run_pool_program(
        &failing_worker_program("first(1)", 2),
        mock_registry_default("bad"),
        None,
    )
    .await
    .expect_err("all workers must fail the pool");
    assert_eq!(
        err.to_string(),
        "pool error: pool 'workers': fewer than 1 workers succeeded: flow error: text.to_number: 'bad' is not a number"
    );
}

// ── Executor integration ─────────────────────────────────────────────────────

#[tokio::test]
async fn pool_via_executor_direct_call() {
    use forge::runtime::executor::TaskExecutor;

    let registry = mock_registry_with_sequence(vec![
        "consensus answer".to_string(),
        "consensus answer".to_string(),
        "different answer".to_string(),
    ]);

    let task = reason_task("checker");
    let pool_item = spanned(TopLevel::Pool(pool_decl_node(
        "my_pool",
        "checker",
        3.0,
        PoolStrategy::Majority,
        None,
        None,
    )));

    // fn main: result = my_pool("check", "input") ; say result
    let main = spanned(TopLevel::FnMain(FnMainDecl {
        body: vec![
            spanned(Stmt::Bind(
                spanned("result".to_string()),
                spanned(Expr::Call(CallExpr {
                    name: spanned("my_pool".to_string()),
                    args: vec![
                        spanned(CallArg {
                            label: None,
                            value: str_expr("check"),
                        }),
                        spanned(CallArg {
                            label: None,
                            value: str_expr("test claim"),
                        }),
                    ],
                })),
            )),
            spanned(Stmt::Say(spanned(Expr::Ident("result".to_string())))),
        ],
    }));

    let program = program_with(vec![task, pool_item, main]);
    let executor = TaskExecutor::new(program, registry, None);
    let result = executor.run().await.unwrap();
    // run() returns a ConfidentValue; say outputs to the internal buffer
    // The fact that it succeeded without error is the key assertion
    assert!(matches!(result.value, Value::Unit | Value::Text(_)));
}

#[tokio::test]
async fn pool_via_send_method_call() {
    use forge::runtime::executor::TaskExecutor;

    let registry = mock_registry_default("agreed answer");

    let task = reason_task("checker");
    let pool_item = spanned(TopLevel::Pool(pool_decl_node(
        "my_pool",
        "checker",
        2.0,
        PoolStrategy::Fastest,
        None,
        None,
    )));

    // fn main: result = my_pool.send("run", "input") ; say result
    let main = spanned(TopLevel::FnMain(FnMainDecl {
        body: vec![
            spanned(Stmt::Bind(
                spanned("result".to_string()),
                spanned(Expr::MethodCall(
                    Box::new(spanned(Expr::Ident("my_pool".to_string()))),
                    spanned("send".to_string()),
                    vec![
                        spanned(CallArg {
                            label: None,
                            value: str_expr("run"),
                        }),
                        spanned(CallArg {
                            label: None,
                            value: str_expr("some input"),
                        }),
                    ],
                )),
            )),
            spanned(Stmt::Say(spanned(Expr::Ident("result".to_string())))),
        ],
    }));

    let program = program_with(vec![task, pool_item, main]);
    let executor = TaskExecutor::new(program, registry, None);
    let result = executor.run().await.unwrap();
    assert!(matches!(result.value, Value::Unit | Value::Text(_)));
}

// ── Fact-check specific tests (issue #63) ───────────────────────────────────

#[tokio::test]
async fn fact_check_majority_pass() {
    // 2/3 agree on identical "YES" answer — consensus with 0.67 agreement.
    // Use identical responses for the 2 agreeing workers so concurrent
    // dispatch order does not affect the majority result.
    let registry = mock_registry_with_sequence(vec![
        "YES this claim is accurate".to_string(),
        "YES this claim is accurate".to_string(),
        "NO this claim is inaccurate".to_string(),
    ]);

    let task = reason_task("fact_checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node(
        "fact_check_panel",
        "fact_checker",
        3.0,
        PoolStrategy::Majority,
        Some(Duration {
            value: 30,
            unit: DurationUnit::Seconds,
        }),
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool
        .send("check", vec![text_arg("FORGE has 14 primitives")])
        .await
        .unwrap();

    // Should return consensus (YES) — 2 identical answers cluster together
    assert!(
        matches!(&result.value, Value::Text(s) if s.contains("YES")),
        "expected YES consensus, got: {:?}",
        result.value
    );
    // Source should be ConsensusAgreement with ~0.67 agreement
    assert!(
        matches!(result.source, ConfidenceSource::ConsensusAgreement(a) if a > 0.6 && a < 0.8),
        "expected agreement ~0.67, got: {:?}",
        result.source
    );
}

#[tokio::test]
async fn fact_check_majority_fail() {
    // 2/3 agree on identical "NO" answer
    let registry = mock_registry_with_sequence(vec![
        "NO this claim is false".to_string(),
        "NO this claim is false".to_string(),
        "YES this is correct".to_string(),
    ]);

    let task = reason_task("fact_checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node(
        "fact_check_panel",
        "fact_checker",
        3.0,
        PoolStrategy::Majority,
        Some(Duration {
            value: 30,
            unit: DurationUnit::Seconds,
        }),
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool
        .send("check", vec![text_arg("FORGE has 100 primitives")])
        .await
        .unwrap();

    // Should return consensus (NO)
    assert!(
        matches!(&result.value, Value::Text(s) if s.contains("NO")),
        "expected NO consensus, got: {:?}",
        result.value
    );
}

#[tokio::test]
async fn fact_check_unanimous() {
    // 3/3 agree — unanimous, agreement = 1.0
    let registry = mock_registry_with_sequence(vec![
        "YES this is accurate".to_string(),
        "YES this is accurate".to_string(),
        "YES this is accurate".to_string(),
    ]);

    let task = reason_task("fact_checker");
    let program = program_with(vec![task]);
    let decl = pool_decl_node(
        "fact_check_panel",
        "fact_checker",
        3.0,
        PoolStrategy::Majority,
        None,
        None,
    );

    let pool = PoolExecutor::new(decl, &program, registry, None).unwrap();
    let result = pool
        .send("check", vec![text_arg("test claim")])
        .await
        .unwrap();

    // Should be .sure() with agreement 1.0
    assert!(result.sure(), "expected .sure() for unanimous agreement");
    assert!(
        matches!(result.source, ConfidenceSource::ConsensusAgreement(a) if a > 0.99),
        "expected agreement ~1.0, got: {:?}",
        result.source
    );
}

// ── Retiring pool workers (#751) ─────────────────────────────────────────────

async fn run_retiring_pool(
    worker_kind: &str,
    strategy: &str,
    fallback: bool,
) -> (
    Result<ConfidentValue, forge::runtime::executor::RuntimeError>,
    Vec<String>,
) {
    use forge::runtime::executor::TaskExecutor;

    let worker_decl = match worker_kind {
        "agent" => {
            r#"agent w
  on ask
    say "worker done"
    retire"#
        }
        "task" => {
            r#"task w
  do
    say "worker done"
    retire"#
        }
        other => panic!("unknown pool worker kind: {other}"),
    };
    let fallback_decl = if fallback {
        r#"task backup
  needs input: Text
  gives Text
  do
    say "fallback ran"
    give "fallback value"

"#
    } else {
        ""
    };
    let fallback_line = if fallback { "  fallback: backup\n" } else { "" };
    let source = format!(
        r#"{worker_decl}

{fallback_decl}pool team
  workers: w * 2
  strategy: {strategy}
{fallback_line}
fn main
  r = team.send("ask", "x")
  say "after pool"
  give r
"#
    );
    let program = forge::parser::parse(&source).expect("retiring pool program must parse");
    let executor =
        TaskExecutor::new(program, mock_registry_default("unused"), None).with_stdout_echo(false);
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result, outputs)
}

#[tokio::test]
async fn all_agent_pool_retire_finishes_workers_and_continues_caller() {
    let (result, outputs) = run_retiring_pool("agent", "all", false).await;
    let value = result
        .expect("a retiring worker must not fail the pool")
        .value;
    let Value::Array(items) = value else {
        panic!("expected Array of Unit, got {value:?}");
    };
    assert_eq!(items.len(), 2, "each worker must have an entry");
    assert!(
        items.iter().all(|item| matches!(item.value, Value::Unit)),
        "a retired worker's entry must be Unit: {items:?}"
    );
    assert_eq!(
        outputs
            .iter()
            .filter(|line| line.as_str() == "worker done")
            .count(),
        2,
        "both workers must run before the pool returns: {outputs:?}"
    );
    assert!(
        outputs.iter().any(|line| line == "after pool"),
        "caller must continue after the retiring workers: {outputs:?}"
    );
}

#[tokio::test]
async fn all_task_pool_retire_finishes_workers_and_continues_caller() {
    let (result, outputs) = run_retiring_pool("task", "all", false).await;
    let value = result
        .expect("a retiring worker must not fail the pool")
        .value;
    let Value::Array(items) = value else {
        panic!("expected Array of Unit, got {value:?}");
    };
    assert_eq!(items.len(), 2, "each worker must have an entry");
    assert!(
        items.iter().all(|item| matches!(item.value, Value::Unit)),
        "a retired worker's entry must be Unit: {items:?}"
    );
    assert_eq!(
        outputs
            .iter()
            .filter(|line| line.as_str() == "worker done")
            .count(),
        2,
        "both workers must run before the pool returns: {outputs:?}"
    );
    assert!(
        outputs.iter().any(|line| line == "after pool"),
        "caller must continue after the retiring workers: {outputs:?}"
    );
}

async fn assert_retiring_worker_gives_no_answer(worker_kind: &str, strategy: &str) {
    let (result, outputs) = run_retiring_pool(worker_kind, strategy, true).await;
    let value = result
        .unwrap_or_else(|e| {
            panic!("{worker_kind} {strategy}: fallback must resolve the pool: {e:?}")
        })
        .value;
    assert!(
        matches!(value, Value::Text(ref text) if text == "fallback value"),
        "{worker_kind} {strategy}: fallback value must be the result, got {value:?}: {outputs:?}"
    );
    assert!(
        outputs.iter().any(|line| line == "fallback ran"),
        "{worker_kind} {strategy}: fallback must run: {outputs:?}"
    );

    let (result, outputs) = run_retiring_pool(worker_kind, strategy, false).await;
    let err = result.err().unwrap_or_else(|| {
        panic!("{worker_kind} {strategy}: without a fallback the caller must fail")
    });
    assert!(
        matches!(err, forge::runtime::executor::RuntimeError::PoolError(_)),
        "{worker_kind} {strategy}: expected PoolError, got {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.ends_with("all workers failed") || message.ends_with("workers succeeded"),
        "{worker_kind} {strategy}: a retired worker must not add an error reason: {message}"
    );
    assert!(
        !message.contains("retire"),
        "{worker_kind} {strategy}: a retired worker's internal signal must not be shown: {message}"
    );
    assert!(
        !outputs.iter().any(|line| line == "after pool"),
        "{worker_kind} {strategy}: caller must not continue after the pool failed: {outputs:?}"
    );
}

#[tokio::test]
async fn fastest_agent_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("agent", "fastest").await;
}

#[tokio::test]
async fn fastest_task_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("task", "fastest").await;
}

#[tokio::test]
async fn first_agent_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("agent", "first(1)").await;
}

#[tokio::test]
async fn first_task_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("task", "first(1)").await;
}

#[tokio::test]
async fn majority_agent_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("agent", "majority").await;
}

#[tokio::test]
async fn majority_task_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("task", "majority").await;
}

#[tokio::test]
async fn quorum_agent_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("agent", "quorum(2)").await;
}

#[tokio::test]
async fn quorum_task_pool_retire_gives_no_answer() {
    assert_retiring_worker_gives_no_answer("task", "quorum(2)").await;
}

// ── Agent handler parameters (#884) ──────────────────────────────────────────

fn agent_pool_program(strategy: &str, call: &str, handler_body: &str) -> String {
    format!(
        r#"agent helper
  on ask(q: Text)
{handler_body}

pool helpers
  workers: helper * 2
  strategy: {strategy}

fn main
  give {call}
"#
    )
}

#[tokio::test]
async fn agent_pool_binds_declared_handler_parameters_for_every_strategy_and_call_form() {
    let strategies = ["fastest", "all", "majority", "quorum(2)", "first(1)"];
    let calls = [r#"helpers("ask", "hi")"#, r#"helpers.send("ask", "hi")"#];
    for strategy in strategies {
        for call in calls {
            let source = agent_pool_program(strategy, call, r#"    give "got {q}""#);
            let result = run_pool_program(&source, mock_registry_default("unused"), None)
                .await
                .unwrap_or_else(|e| panic!("{strategy} {call}: {e}"));
            if strategy == "all" {
                let Value::Array(items) = &result.value else {
                    panic!("{strategy} {call}: expected Array, got {:?}", result.value);
                };
                assert_eq!(items.len(), 2);
                assert!(
                    items
                        .iter()
                        .all(|item| matches!(&item.value, Value::Text(s) if s == "got hi")),
                    "{strategy} {call}: {items:?}"
                );
            } else {
                assert!(
                    matches!(&result.value, Value::Text(s) if s == "got hi"),
                    "{strategy} {call}: {:?}",
                    result.value
                );
            }
        }
    }
}

#[tokio::test]
async fn agent_pool_keeps_arg_n_bindings_and_argument_types() {
    let source = agent_pool_program(
        "fastest",
        r#"helpers("ask", 41)"#,
        r#"    give "{q} {arg_0}""#,
    );
    let text = run_pool_program(&source, mock_registry_default("unused"), None)
        .await
        .expect("text pool call");
    assert!(
        matches!(&text.value, Value::Text(s) if s == "41 41"),
        "{:?}",
        text.value
    );

    let source = "agent helper\n  on ask(n: Number)\n    give n + 1\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"ask\", 41)\n";
    let number = run_pool_program(source, mock_registry_default("unused"), None)
        .await
        .expect("number pool call");
    assert!(
        matches!(&number.value, Value::Number(n) if *n == 42.0),
        "{:?}",
        number.value
    );
}

#[tokio::test]
async fn agent_pool_event_handler_keeps_event_field_bindings() {
    let cases = [
        (
            "declared parameter",
            "event Work\n  n: Text\n\nagent helper\n  subscribe Work\n  on Work(n: Text)\n    give \"got {n}\"\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"Work\", \"hi\")\n",
        ),
        (
            "implicit field",
            "event Work\n  n: Text\n\nagent helper\n  subscribe Work\n  on Work\n    give \"got {n}\"\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"Work\", \"hi\")\n",
        ),
    ];
    for (label, source) in cases {
        let result = run_pool_program(source, mock_registry_default("unused"), None)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(
            matches!(&result.value, Value::Text(s) if s == "got hi"),
            "{label}: {:?}",
            result.value
        );
    }
}

#[tokio::test]
async fn agent_pool_rejects_wrong_handler_argument_count_without_fallback() {
    for (call, expected) in [
        ("helpers(evt)", "got 0"),
        ("helpers(evt, \"hi\", \"extra\")", "got 2"),
        ("helpers.send(evt)", "got 0"),
        ("helpers.send(evt, \"hi\", \"extra\")", "got 2"),
    ] {
        let source = format!(
            r#"agent helper
  on ask(q: Text)
    give "got {{q}}"

task backup
  needs q: Text
  gives Text
  do
    give "fallback"

pool helpers
  workers: helper * 2
  strategy: fastest
  fallback: backup

fn main
  evt = "ask"
  give {call}
"#
        );
        let err = run_pool_program(&source, mock_registry_default("unused"), None)
            .await
            .expect_err("wrong argument count must fail");
        let message = err.to_string();
        assert!(message.contains("handler 'ask'"), "{call}: {message}");
        assert!(message.contains("expected 1 argument"), "{call}: {message}");
        assert!(message.contains(expected), "{call}: {message}");
        assert!(!message.contains("fallback"), "{call}: {message}");
    }
}

#[tokio::test]
async fn agent_pool_declared_event_arguments_follow_event_field_order() {
    let source = "event Work\n  a: Text\n  b: Text\n\nagent helper\n  subscribe Work\n  on Work(b: Text, a: Text)\n    give \"{b}\"\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"Work\", \"A\", \"B\")\n";
    let result = run_pool_program(source, mock_registry_default("unused"), None)
        .await
        .expect("declared event pool call");
    assert!(
        matches!(&result.value, Value::Text(s) if s == "B"),
        "{:?}",
        result.value
    );
}

#[tokio::test]
async fn agent_pool_declared_event_subset_handler_reads_other_fields() {
    let source = "event Work\n  a: Text\n  b: Text\n\nagent helper\n  subscribe Work\n  on Work(b: Text)\n    give \"{a}-{b}\"\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"Work\", \"A\", \"B\")\n";
    let result = run_pool_program(source, mock_registry_default("unused"), None)
        .await
        .expect("declared event subset handler");
    assert!(
        matches!(&result.value, Value::Text(s) if s == "A-B"),
        "{:?}",
        result.value
    );
}

#[tokio::test]
async fn agent_pool_rejects_wrong_declared_event_argument_count() {
    let source = "event Work\n  a: Text\n  b: Text\n\nagent helper\n  subscribe Work\n  on Work(b: Text)\n    give \"{b}\"\n\npool helpers\n  workers: helper * 2\n  strategy: fastest\n\nfn main\n  give helpers(\"Work\", \"A\")\n";
    let err = run_pool_program(source, mock_registry_default("unused"), None)
        .await
        .expect_err("wrong declared-event argument count must fail");
    let message = err.to_string();
    assert!(message.contains("handler 'Work'"), "{message}");
    assert!(message.contains("expected 2 arguments"), "{message}");
    assert!(message.contains("got 1"), "{message}");
}
