// Regression tests for #615: a pool worker's fatal state error ends the pool
// call instead of being treated as a failed answer.

use std::sync::Arc;

use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::LiveStateClaim;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::storage::ForgeStorage;

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(MockProvider::new("mock")));
    Arc::new(registry)
}

fn pool_program() -> &'static str {
    r#"agent Target
  memory persistent
    note: Text
  on start
    say "target"

task Worker
  needs input: Text
  gives Text
  do
    spawn Target as "t"
    give "worker"

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool workers
  workers: Worker * 1
  strategy: fastest
  fallback: Backup

fn main
  result = workers.send("run", "probe")
  say result
"#
}

async fn run_pool(storage: Arc<ForgeStorage>) -> (Result<(), RuntimeError>, Vec<String>) {
    let executor = TaskExecutor::new(parse_program(pool_program()), mock_providers(), None)
        .with_stdout_echo(false)
        .with_storage(storage);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), executor.run())
        .await
        .expect("the pool call must not hang")
        .map(|_| ());
    (result, executor.outputs())
}

/// A task worker's `spawn` fails with the target's damaged stored value; the
/// pool must return that storage error and not run its fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_returns_worker_storage_error_without_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(ForgeStorage::open(&temp.path().join("store.redb")).expect("open storage"));
    storage
        .store("agent:Target:memory", "{ definitely not memory json")
        .unwrap();

    let (result, outputs) = run_pool(storage).await;
    let err = result.expect_err("the worker's storage error must fail the pool call");
    assert!(
        matches!(&err, RuntimeError::Storage { key, .. } if key == "agent:Target:memory"),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(
        !outputs.iter().any(|line| line == "fallback-ran"),
        "the fallback must not run after a terminal error: {outputs:?}"
    );
}

/// A task worker's `spawn` hits a held live-state claim; the pool must return
/// `DuplicateAgentState` and not run its fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_returns_worker_duplicate_state_error_without_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(ForgeStorage::open(&temp.path().join("store.redb")).expect("open storage"));
    let claim = LiveStateClaim::acquire(storage.clone(), "Target").expect("held live claim");

    let (result, outputs) = run_pool(storage).await;
    let err = result.expect_err("the worker's duplicate-state error must fail the pool call");
    assert!(
        matches!(&err, RuntimeError::DuplicateAgentState { agent } if agent == "Target"),
        "expected duplicate-state error, got {err:?}"
    );
    assert!(
        !outputs.iter().any(|line| line == "fallback-ran"),
        "the fallback must not run after a terminal error: {outputs:?}"
    );
    drop(claim);
}
