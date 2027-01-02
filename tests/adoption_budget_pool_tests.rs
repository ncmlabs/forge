// Regression tests for #602: budget errors in pools and detached children.
//
// Decisions 14 (pool strategies never turn exhaustion into success),
// 18 (a detached child's terminal error fails the run) and
// 21 (fastest losers are drained and accounted when a budget is configured).

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{Program, TopLevel};
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::pool::PoolExecutor;
use forge::runtime::system::SystemRuntime;
use forge::tracer::Tracer;
use tokio::sync::mpsc;
use tokio::sync::{Barrier, Notify};

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn system_decl(program: &Program) -> forge::ast::SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

fn priced_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        cost_per_1k_input_tokens: 1.0,
        cost_per_1k_output_tokens: 1.0,
        ..Default::default()
    }
}

fn response(name: &str, content: &str, cost_usd: f32) -> CompletionResponse {
    CompletionResponse {
        content: content.to_string(),
        tool_calls: vec![],
        tokens_in: 10,
        tokens_out: 5,
        latency_ms: 1,
        model_used: "mock-model".to_string(),
        provider_name: name.to_string(),
        cost_usd,
        confidence: forge::llm::AnswerConfidence::measured(0.85),
    }
}

// ── Pool strategy budget provider ────────────────────────────────────────────

struct PoolBudgetProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
    gate_sibling: bool,
    release_sibling: Arc<Notify>,
    sibling_done: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl LLMProvider for PoolBudgetProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        // Both workers must pass admission and enter the provider before one
        // crosses the budget, so the sibling really is in flight.
        self.barrier.wait().await;
        if idx == 0 {
            Ok(response(&self.name, "crossing answer", 2.0))
        } else {
            if self.gate_sibling {
                self.release_sibling.notified().await;
            }
            let _ = self.sibling_done.send(());
            // Zero cost: the sibling succeeds even though the latch is set.
            Ok(response(&self.name, "sibling answer", 0.0))
        }
    }
}

fn budget_pool_source(strategy: &str) -> String {
    format!(
        r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "probe {{input}}"
    give result

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool workers
  workers: Worker * 2
  strategy: {strategy}
  fallback: Backup

fn main
  result = try workers.send("run", "probe") or "or-fallback"
  say result
"#
    )
}

async fn assert_source_rejects_budget(label: &str, src: &str, gate_sibling: bool) {
    let program = parse_program(src);
    let calls = Arc::new(AtomicUsize::new(0));
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(PoolBudgetProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            barrier: Arc::new(Barrier::new(2)),
            gate_sibling,
            release_sibling: release.clone(),
            sibling_done: done_tx,
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    if gate_sibling {
        release.notify_one();
    }
    let err = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("pool call hung instead of propagating the budget error")
        .expect_err("a pool worker budget error must end the pool call");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{label}: unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "{label}: both workers must have been dispatched"
    );
    assert!(tracker.is_exhausted(), "{label}");
    assert!(
        !executor
            .outputs()
            .iter()
            .any(|line| line == "fallback-ran" || line == "or-fallback"),
        "{label}: try/or and pool fallback must not run: {:?}",
        executor.outputs()
    );

    tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
        .await
        .expect("sibling worker must not hang")
        .expect("sibling completion signal");
}

async fn assert_strategy_rejects_budget(strategy: &str) {
    let gate_sibling = strategy == "fastest" || strategy == "first(1)";
    assert_source_rejects_budget(strategy, &budget_pool_source(strategy), gate_sibling).await;
}

#[tokio::test]
async fn fastest_pool_returns_budget_error_not_sibling_success() {
    assert_strategy_rejects_budget("fastest").await;
}

#[tokio::test]
async fn first_pool_returns_budget_error_not_sibling_success() {
    assert_strategy_rejects_budget("first(1)").await;
}

#[tokio::test]
async fn all_pool_returns_budget_error_not_sibling_success() {
    assert_strategy_rejects_budget("all").await;
}

#[tokio::test]
async fn majority_pool_returns_budget_error_not_sibling_success() {
    assert_strategy_rejects_budget("majority").await;
}

#[tokio::test]
async fn quorum_pool_returns_budget_error_not_sibling_success() {
    assert_strategy_rejects_budget("quorum(2)").await;
}

#[tokio::test]
async fn agent_pool_returns_budget_error_not_sibling_success() {
    let src = r#"use
  llm.reason

agent Worker
  on run
    result = reason "agent probe"
    give result

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool workers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = try workers.send("run", "probe") or "or-fallback"
  say result
"#;
    assert_source_rejects_budget("agent pool", src, true).await;
}

#[tokio::test]
async fn nested_pool_returns_budget_error_not_sibling_success() {
    let src = r#"use
  llm.reason

task Leaf
  needs input: Text
  gives Text
  do
    result = reason "leaf {input}"
    give result

task Outer
  needs input: Text
  gives Text
  do
    result = inner.send("run", input)
    give result

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool inner
  workers: Leaf * 2
  strategy: all

pool outer
  workers: Outer * 1
  strategy: fastest
  fallback: Backup

fn main
  result = try outer.send("run", "probe") or "or-fallback"
  say result
"#;
    assert_source_rejects_budget("nested pool", src, false).await;
}

// ── Exhausted before send ────────────────────────────────────────────────────

struct CountingProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LLMProvider for CountingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(response(&self.name, "should not run", 1.0))
    }
}

#[tokio::test]
async fn exhausted_tracker_refuses_pool_before_dispatch() {
    let program = parse_program(&budget_pool_source("fastest"));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(CountingProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    tracker.record_usage(0, 0, 2.0).unwrap_err();
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker)
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("an exhausted tracker must refuse pool dispatch");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no worker or fallback may be dispatched"
    );
    assert!(executor.outputs().is_empty());
}

// ── Zero budget and free workers ─────────────────────────────────────────────

#[tokio::test]
async fn free_task_pool_runs_under_a_zero_budget() {
    let program = parse_program(
        r#"task Worker
  needs input: Text
  gives Text
  do
    give "free-task"

pool workers
  workers: Worker * 2
  strategy: fastest

fn main
  result = workers.send("run", "x")
  say result
"#,
    );
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(MockProvider::new("mock")));
    let tracker = CostTracker::new(Some(0.0), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    executor
        .run()
        .await
        .expect("a deterministic task pool must run under a zero budget");
    assert_eq!(executor.outputs(), vec!["free-task".to_string()]);
    assert!(!tracker.is_latched_exhausted());
    assert_eq!(tracker.summary().total_cost_usd, 0.0);
}

#[tokio::test]
async fn free_agent_pool_runs_under_a_zero_budget() {
    let program = parse_program(
        r#"use
  llm.reason

agent Worker
  on run
    result = reason "free agent call"
    give result

pool workers
  workers: Worker * 2
  strategy: fastest

fn main
  result = workers.send("run", "x")
  say result
"#,
    );
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("free-agent")),
    );
    let tracker = CostTracker::new(Some(0.0), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    executor
        .run()
        .await
        .expect("a free agent pool must run under a zero budget");
    assert_eq!(executor.outputs(), vec!["free-agent".to_string()]);
    assert!(!tracker.is_latched_exhausted());
    assert_eq!(tracker.summary().total_cost_usd, 0.0);
}

// ── Fallback task's own call hits the budget ─────────────────────────────────

struct FallbackBudgetProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LLMProvider for FallbackBudgetProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx < 2 {
            Err(ProviderError::Unavailable {
                provider: self.name.clone(),
                reason: "worker failed".to_string(),
            })
        } else {
            Ok(response(&self.name, "fallback answer", 2.0))
        }
    }
}

#[tokio::test]
async fn pool_fallback_call_that_crosses_budget_returns_budget_error() {
    let src = r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "worker probe {input}"
    give result

task Backup
  needs input: Text
  gives Text
  do
    result = reason "fallback probe {input}"
    give result

pool workers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = try workers.send("run", "probe") or "or-fallback"
  say result
"#;
    let program = parse_program(src);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FallbackBudgetProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("a fallback call crossing the budget must fail");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "two workers then one fallback call"
    );
    assert!(tracker.is_exhausted());
    assert!(executor.outputs().is_empty());
}

struct FallbackLatchProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    tracker: CostTracker,
}

#[async_trait]
impl LLMProvider for FallbackLatchProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx < 2 {
            Err(ProviderError::Unavailable {
                provider: self.name.clone(),
                reason: "worker failed".to_string(),
            })
        } else {
            let _ = self.tracker.record_usage(0, 0, 2.0);
            Ok(response(&self.name, "free fallback answer", 0.0))
        }
    }
}

#[tokio::test]
async fn exhausted_tracker_overrides_fallback_success() {
    let src = r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "worker probe {input}"
    give result

task Backup
  needs input: Text
  gives Text
  do
    result = reason "fallback probe {input}"
    give result

pool workers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = try workers.send("run", "probe") or "or-fallback"
  say result
"#;
    let program = parse_program(src);
    let calls = Arc::new(AtomicUsize::new(0));
    let tracker = CostTracker::new(Some(0.001), 100);
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FallbackLatchProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            tracker: tracker.clone(),
        }),
    );
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("an exhausted tracker must win over a successful fallback");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(tracker.is_exhausted());
    assert!(executor.outputs().is_empty());
}

struct FallbackExitProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    tracker: CostTracker,
}

#[async_trait]
impl LLMProvider for FallbackExitProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx < 2 {
            Err(ProviderError::Unavailable {
                provider: self.name.clone(),
                reason: "worker failed".to_string(),
            })
        } else {
            // Latch the budget during the fallback, then let the fallback task
            // reach proc.exit(7).
            let _ = self.tracker.record_usage(0, 0, 2.0);
            Ok(response(&self.name, "fallback answer", 0.0))
        }
    }
}

#[tokio::test]
async fn pool_fallback_proc_exit_wins_over_budget_latched_meanwhile() {
    let src = r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "worker probe {input}"
    give result

task Backup
  needs input: Text
  gives Text
  do
    result = reason "fallback probe {input}"
    say result
    proc.exit(7)

pool workers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = try workers.send("run", "probe") or "or-fallback"
  say result
"#;
    let program = parse_program(src);
    let calls = Arc::new(AtomicUsize::new(0));
    let tracker = CostTracker::new(Some(0.001), 100);
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FallbackExitProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            tracker: tracker.clone(),
        }),
    );
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("the fallback's proc.exit(7) must end the run");
    assert!(matches!(err, RuntimeError::Exit(7)), "{err:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(tracker.is_exhausted());
    assert_eq!(executor.outputs(), vec!["fallback answer".to_string()]);
}

// ── Fastest losers with and without a budget (decision 21) ───────────────────

struct FastestProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
    slow_started: mpsc::UnboundedSender<()>,
    release_slow: Arc<Notify>,
    slow_done: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl LLMProvider for FastestProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        self.barrier.wait().await;
        if idx == 0 {
            Ok(response(&self.name, "fast answer", 0.1))
        } else {
            let _ = self.slow_started.send(());
            self.release_slow.notified().await;
            let _ = self.slow_done.send(());
            Ok(response(&self.name, "slow answer", 0.2))
        }
    }
}

fn fastest_source(timeout: Option<&str>) -> String {
    let timeout_line = timeout
        .map(|timeout| format!("  timeout: {timeout}\n"))
        .unwrap_or_default();
    format!(
        r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "race {{input}}"
    give result

pool racers
  workers: Worker * 2
  strategy: fastest
{timeout_line}

fn main
  result = racers.send("run", "x")
  say result
"#
    )
}

fn fastest_setup(
    budget: Option<f32>,
) -> (
    TaskExecutor,
    CostTracker,
    Arc<AtomicUsize>,
    Arc<Notify>,
    mpsc::UnboundedReceiver<()>,
    mpsc::UnboundedReceiver<()>,
) {
    fastest_setup_with_timeout(budget, None)
}

fn fastest_setup_with_timeout(
    budget: Option<f32>,
    timeout: Option<&str>,
) -> (
    TaskExecutor,
    CostTracker,
    Arc<AtomicUsize>,
    Arc<Notify>,
    mpsc::UnboundedReceiver<()>,
    mpsc::UnboundedReceiver<()>,
) {
    let program = parse_program(&fastest_source(timeout));
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FastestProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            barrier: Arc::new(Barrier::new(2)),
            slow_started: started_tx,
            release_slow: release.clone(),
            slow_done: done_tx,
        }),
    );
    let tracker = CostTracker::new(budget, 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);
    (executor, tracker, calls, release, started_rx, done_rx)
}

#[tokio::test]
async fn fastest_with_budget_waits_for_every_worker_and_counts_it() {
    let (executor, tracker, calls, release, mut started_rx, mut done_rx) =
        fastest_setup(Some(10.0));
    let mut run = tokio::spawn(async move {
        let result = executor.run().await;
        (result, executor.outputs())
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .expect("slow worker must start")
        .expect("slow worker started signal");
    assert!(
        (tracker.summary().total_cost_usd - 0.1).abs() < 1e-6,
        "only the winner is recorded while the slow worker is still in flight: {:?}",
        tracker.summary()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut run)
            .await
            .is_err(),
        "the pool returned before the slow worker finished"
    );

    release.notify_one();
    let (result, outputs) = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("pool call must finish after the slow worker is released")
        .expect("executor task");
    result.expect("the fast winner must return as before");
    assert_eq!(outputs, vec!["fast answer".to_string()]);
    assert_eq!(done_rx.recv().await, Some(()));
    assert!(
        (tracker.summary().total_cost_usd - 0.3).abs() < 1e-5,
        "both workers' usage must be recorded before the pool returns: {:?}",
        tracker.summary()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fastest_with_budget_and_pool_timeout_aborts_the_loser() {
    let started = tokio::time::Instant::now();
    let (executor, tracker, calls, release, mut started_rx, mut done_rx) =
        fastest_setup_with_timeout(Some(10.0), Some("1s"));
    let run = tokio::spawn(async move {
        let result = executor.run().await;
        (result, executor.outputs())
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .expect("slow worker must start")
        .expect("slow worker started signal");
    let (result, outputs) = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .expect("the pool must return when its timeout expires")
        .expect("executor task");
    result.expect("the strategy answer must survive the drain timeout");
    assert_eq!(outputs, vec!["fast answer".to_string()]);
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "the pool must wait until its timeout before returning: {:?}",
        started.elapsed()
    );

    release.notify_one();
    let completed = tokio::time::timeout(Duration::from_millis(100), done_rx.recv()).await;
    assert!(
        !matches!(completed, Ok(Some(()))),
        "the worker that outlived the pool timeout must be aborted"
    );
    assert!(
        (tracker.summary().total_cost_usd - 0.1).abs() < 1e-6,
        "aborted worker spend must not be recorded: {:?}",
        tracker.summary()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fastest_without_budget_aborts_the_loser() {
    let (executor, tracker, calls, release, _started_rx, mut done_rx) = fastest_setup(None);
    executor.run().await.expect("the fast winner must return");
    assert_eq!(executor.outputs(), vec!["fast answer".to_string()]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // If the loser had not been aborted, releasing it would complete it.
    release.notify_one();
    let completed = tokio::time::timeout(Duration::from_millis(100), done_rx.recv()).await;
    assert!(
        !matches!(completed, Ok(Some(()))),
        "without a budget the slower worker must be aborted"
    );
    assert!(
        (tracker.summary().total_cost_usd - 0.1).abs() < 1e-6,
        "aborted worker spend must not be recorded: {:?}",
        tracker.summary()
    );
}

struct ExitRaceProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
    slow_started: mpsc::UnboundedSender<()>,
    blocked_dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl LLMProvider for ExitRaceProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            self.barrier.wait().await;
            Ok(response(&self.name, "exit", 0.1))
        } else {
            let _blocked = DropFlag(self.blocked_dropped.clone());
            let _ = self.slow_started.send(());
            self.barrier.wait().await;
            std::future::pending::<()>().await;
            unreachable!("the blocked sibling is aborted")
        }
    }
}

#[tokio::test]
async fn budget_pool_proc_exit_ends_run_and_aborts_blocked_sibling() {
    let src = r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "race {input}"
    if result == "exit"
      proc.exit(7)
    give result

pool racers
  workers: Worker * 2
  strategy: fastest

fn main
  result = racers.send("run", "x")
  say result
"#;
    let program = parse_program(src);
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let blocked_dropped = Arc::new(AtomicBool::new(false));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(ExitRaceProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            barrier: Arc::new(Barrier::new(2)),
            slow_started: started_tx,
            blocked_dropped: blocked_dropped.clone(),
        }),
    );
    let tracker = CostTracker::new(Some(10.0), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_cost_tracker(tracker.clone())
        .with_stdout_echo(false);
    let mut run = tokio::spawn(async move {
        let result = executor.run().await;
        (result, executor.outputs())
    });

    tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .expect("blocked sibling must start")
        .expect("blocked sibling started signal");
    let (result, outputs) = tokio::time::timeout(Duration::from_secs(2), &mut run)
        .await
        .expect("a budget pool must end on proc.exit without waiting for a blocked sibling")
        .expect("executor task");
    let err = result.expect_err("proc.exit(7) must end the run");
    assert!(matches!(err, RuntimeError::Exit(7)), "{err:?}");
    assert!(outputs.is_empty(), "{outputs:?}");

    assert!(
        blocked_dropped.load(Ordering::SeqCst),
        "the blocked sibling must be aborted when send returns"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(tracker.summary().budget_usd.is_some());
    assert!(
        (tracker.summary().total_cost_usd - 0.1).abs() < 1e-6,
        "the exiting worker's cost must be in the tracker: {:?}",
        tracker.summary()
    );
}

struct SendExitProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    release_exit: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for SendExitProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            Ok(response(&self.name, "sure", 0.1))
        } else {
            self.release_exit.notified().await;
            Ok(response(&self.name, "exit", 0.2))
        }
    }
}

#[tokio::test]
async fn budget_pool_send_returns_exit_after_winner_and_skips_fallback() {
    let src = r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    result = reason "race {input}"
    if result == "exit"
      proc.exit(7)
    say "worker answered"
    give result

task Backup
  needs input: Text
  gives Text
  do
    say "fallback-ran"
    give "fallback"

pool racers
  workers: Worker * 2
  strategy: fastest
  fallback: Backup

fn main
  result = racers.send("run", "x")
  say result
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Pool(pool) => Some(pool.clone()),
            _ => None,
        })
        .expect("pool declaration");
    let calls = Arc::new(AtomicUsize::new(0));
    let release_exit = Arc::new(Notify::new());
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(SendExitProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            release_exit: release_exit.clone(),
        }),
    );
    let tracker = CostTracker::new(Some(10.0), 100);
    let output = Arc::new(Mutex::new(Vec::new()));
    let pool = PoolExecutor::new(decl, &program, Arc::new(registry), None)
        .expect("pool builds")
        .with_shared_output(output.clone())
        .with_stdout_echo(false)
        .with_cost_tracker_opt(Some(tracker.clone()));
    let send = tokio::spawn(async move {
        pool.send(
            "run",
            vec![ConfidentValue::deterministic(Value::Text("x".to_string()))],
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if output
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "worker answered")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker A must answer first");
    release_exit.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(2), send)
        .await
        .expect("a budget pool must return Exit without waiting for a fallback")
        .expect("send task");
    assert!(
        matches!(result, Err(RuntimeError::Exit(7))),
        "expected Exit(7), got {result:?}"
    );
    assert!(
        output
            .lock()
            .unwrap()
            .iter()
            .all(|line| line != "fallback-ran"),
        "fallback must not run: {:?}",
        output.lock().unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// ── Detached children (decision 18) ──────────────────────────────────────────

struct FixedCostProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    cost_usd: f32,
}

#[async_trait]
impl LLMProvider for FixedCostProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(response(&self.name, "detached answer", self.cost_usd))
    }
}

struct FailingProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Unavailable {
            provider: self.name.clone(),
            reason: "ordinary child failure".to_string(),
        })
    }
}

const DETACHED_SYSTEM: &str = r#"use
  llm.reason

agent worker
  on start
    result = reason "detached probe"
    say "child-finished"

agent parent
  on start
    spawn worker as "child"
    say "parent-continues"

system detached_probe
  use
    p: parent
"#;

const DETACHED_SYSTEM_WITH_IDLE_SIBLING: &str = r#"use
  llm.reason

event Idle
  n: Number

agent worker
  on start
    result = reason "detached probe"
    say "child-finished"

agent parent
  on start
    spawn worker as "child"
    say "parent-continues"

agent sibling
  subscribe Idle
  on Idle(n: Number)
    say "idle"

system detached_probe
  use
    p: parent
    s: sibling
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_budget_error_fails_the_system() {
    let program = parse_program(DETACHED_SYSTEM);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FixedCostProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            cost_usd: 2.0,
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let output = Arc::new(Mutex::new(Vec::new()));
    let runtime = SystemRuntime::new(
        &decl,
        &program,
        Arc::new(registry),
        Some(Tracer::with_capture()),
        None,
    )
    .expect("system builds")
    .with_run_record(output.clone(), false, Some(tracker.clone()));

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the system must not hang waiting for a failed detached child");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "unexpected result: {result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(tracker.is_exhausted());
    let lines = output.lock().unwrap().clone();
    assert!(
        lines.iter().any(|line| line == "parent-continues"),
        "the spawning parent must continue: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "child-finished"),
        "the crossing child must not publish its result: {lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_budget_error_fails_system_with_shared_infrastructure() {
    let program = parse_program(DETACHED_SYSTEM_WITH_IDLE_SIBLING);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FixedCostProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            cost_usd: 2.0,
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let output = Arc::new(Mutex::new(Vec::new()));
    let tracer = Tracer::with_capture();
    let event_bus = forge::runtime::event_bus::EventBus::new_shared(Some(tracer.clone()));
    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let runtime = SystemRuntime::new(&decl, &program, Arc::new(registry), Some(tracer), None)
        .expect("system builds")
        .with_run_record(output.clone(), false, Some(tracker.clone()))
        .with_shared_infrastructure(event_bus, instance_registry);

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the system must not hang waiting for a failed detached child");
    assert!(
        matches!(result, Err(RuntimeError::BudgetExceeded { .. })),
        "unexpected result: {result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(tracker.is_exhausted());
    let lines = output.lock().unwrap().clone();
    assert!(
        lines.iter().any(|line| line == "parent-continues"),
        "the spawning parent must continue: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "child-finished"),
        "the crossing child must not publish its result: {lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_ordinary_error_does_not_fail_the_run() {
    let program = parse_program(DETACHED_SYSTEM);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(FailingProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
        }),
    );
    let output = Arc::new(Mutex::new(Vec::new()));
    let runtime = SystemRuntime::new(&decl, &program, Arc::new(registry), None, None)
        .expect("system builds")
        .with_run_record(output.clone(), false, None);

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("the system must not hang");
    assert!(
        result.is_ok(),
        "ordinary child error failed the run: {result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let lines = output.lock().unwrap().clone();
    assert!(
        lines.iter().any(|line| line == "parent-continues"),
        "parent output missing: {lines:?}"
    );
}

struct LockedBudgetProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    started: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for LockedBudgetProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.started.send(());
        self.release.notified().await;
        Ok(response(&self.name, "detached answer", 2.0))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_budget_error_is_not_lost_under_registry_lock() {
    let program = parse_program(DETACHED_SYSTEM);
    let decl = system_decl(&program);
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(LockedBudgetProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            started: started_tx,
            release: release.clone(),
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &decl,
        &program,
        Arc::new(registry),
        Some(tracer.clone()),
        None,
    )
    .expect("system builds")
    .with_run_record(Arc::new(Mutex::new(Vec::new())), false, Some(tracker));
    let registry = runtime.instance_registry().clone();
    let mut system = tokio::spawn(async move { runtime.start().await });

    tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .expect("child must start")
        .expect("child started signal");

    let guard = registry.read().await;
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tracer
                .captured_log()
                .iter()
                .any(|(name, _)| name == "budget_exceeded")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child call must cross the budget");
    tokio::task::yield_now().await;
    drop(guard);

    let result = tokio::time::timeout(Duration::from_secs(5), &mut system)
        .await
        .expect("the system must return the detached child's error")
        .expect("system task")
        .expect_err("the detached child's budget error must fail the run");
    assert!(
        matches!(result, RuntimeError::BudgetExceeded { .. }),
        "{result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn finished_detached_child_followed_by_another_spawn_keeps_its_error() {
    let mut registry = InstanceRegistry::new();
    let first = tokio::spawn(async {
        Err(RuntimeError::BudgetExceeded {
            spent: 2.0,
            budget: 1.0,
        })
    });
    while !first.is_finished() {
        tokio::task::yield_now().await;
    }
    registry.track_detached(None, first);

    // Tracking the next child prunes the first (finished) handle. Its result
    // must survive in the finished list instead of being dropped.
    let second = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
    registry.track_detached(None, second);
    assert_eq!(registry.detached_running(None), 1);

    let finished = registry.take_detached_finished(None);
    assert_eq!(finished.len(), 1);
    for handle in finished {
        registry.record_detached_result(None, handle.await);
    }
    let err = registry
        .take_detached_terminal_error(None)
        .expect("the first child's terminal error must be preserved");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    registry.abort_detached();
}

// ── CLI fixture: detached child crosses the budget ───────────────────────────

#[test]
fn cli_detached_child_budget_fixture_exits_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let program = root.join("tests/fixtures/adoption/static/detached_budget.forge");
    let config = root.join("tests/fixtures/adoption/static/detached_budget.config.toml");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("run")
        .arg("--json")
        .arg(&program)
        .current_dir(dir.path())
        .env("FORGE_CONFIG", &config)
        .env("HOME", dir.path())
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT");
    let output = cmd.output().expect("run forge binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let doc: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {stdout}"));
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["type"], "runtime");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("budget exceeded: spent $")),
        "unexpected error envelope: {doc}"
    );
    let lines = doc["data"]["output"].as_array().expect("output array");
    assert!(
        lines.iter().any(|line| line == "parent-continues"),
        "parent continuation missing: {doc}"
    );
}
