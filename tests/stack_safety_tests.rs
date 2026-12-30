// #821: deep expressions and recursion must fail cleanly, never abort the process.

use forge::config::ForgeConfig;
use forge::parser::{self, MAX_NESTING_DEPTH};
use std::sync::Arc;

fn long_sum_program(terms: usize) -> String {
    format!(
        "fn main\n  x = {}\n  say x\n",
        vec!["1"; terms].join(" + ")
    )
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
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock registry"),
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
    use forge::llm::registry::ProviderRegistry;
    use forge::runtime::executor::TaskExecutor;

    let source = long_sum_program(10_000);
    let program = parser::parse(&source).expect("10k-term expression must parse");
    let registry = Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock registry"),
    );
    let executor = TaskExecutor::new(program, registry, None).with_stdout_echo(false);
    executor.run().await.expect("long expression must run");
    assert_eq!(executor.outputs(), vec!["10000".to_string()]);
}
