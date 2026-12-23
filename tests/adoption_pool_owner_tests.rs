// Regression tests for #631: a pool worker shares the run's instance registry
// and owner, so an agent its handler spawns belongs to the run (#638).
//
// Decisions 15 (a pool call refused by a stopped owner runs no worker and no
// fallback) and the slice-3 contract: task workers, agent workers and the
// fallback executor receive the run's registry and owner; winner, timeout,
// fallback and budget behaviour are otherwise unchanged. Order is established
// with provider gates and the shared tracer; timeouts only detect a hang.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::Program;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

/// True once the tracer saw a `say` of `text`. Every `say` — from `fn main`,
/// a worker or a spawned child — emits this event, so a test can order its own
/// gates behind one program statement.
fn said(tracer: &Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "say" && value["text"].as_str() == Some(text))
}

async fn wait_for_say(tracer: &Tracer, text: &str) {
    while !said(tracer, text) {
        tokio::task::yield_now().await;
    }
}

// ── Gated mock provider ──────────────────────────────────────────────────────

/// Reports, on drop, a gated call that was abandoned instead of answered: the
/// visible proof that an aborted worker's call never completed.
struct DropSignal {
    tx: mpsc::UnboundedSender<()>,
    armed: bool,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(());
        }
    }
}

/// A `MockProvider` behind per-prompt gates and counters: the test decides when
/// a call returns, and can prove whether a call happened at all.
struct GatedMock {
    name: String,
    inner: MockProvider,
    /// A call whose prompt contains the pattern parks until its `Notify` fires.
    gates: Vec<(&'static str, Arc<Notify>)>,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedSender<String>,
    dropped: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl LLMProvider for GatedMock {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let prompt = req.prompt.clone();
        let _ = self.entered.send(prompt.clone());
        if let Some((_, release)) = self.gates.iter().find(|(pat, _)| prompt.contains(*pat)) {
            let mut signal = DropSignal {
                tx: self.dropped.clone(),
                armed: true,
            };
            release.notified().await;
            signal.armed = false;
        }
        self.inner.complete(req).await
    }
}

// ── Harness ──────────────────────────────────────────────────────────────────

/// The run's executor plus the handles a test uses to order it.
struct Harness {
    executor: TaskExecutor,
    registry: SharedInstanceRegistry,
    owner: RunOwner,
    tracer: Tracer,
    calls: Arc<AtomicUsize>,
    /// The prompt of every provider call, in arrival order.
    entered: mpsc::UnboundedReceiver<String>,
    /// One signal per gated call abandoned instead of answered.
    dropped: mpsc::UnboundedReceiver<()>,
}

impl Harness {
    /// A budget gives the mock a price, so the first paid call crosses it.
    fn new(src: &str, gates: Vec<(&'static str, Arc<Notify>)>, budget_usd: Option<f32>) -> Self {
        let tracer = Tracer::with_capture();
        let mut mock = MockProvider::new("mock");
        if budget_usd.is_some() {
            mock = mock.with_cost(Some(1.0), Some(1.0));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let (dropped_tx, dropped) = mpsc::unbounded_channel();
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(GatedMock {
                name: "mock".to_string(),
                inner: mock,
                gates,
                calls: calls.clone(),
                entered: entered_tx,
                dropped: dropped_tx,
            }),
        );
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let mut executor = TaskExecutor::new(
            parse_program(src),
            Arc::new(providers),
            Some(tracer.clone()),
        )
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone())
        .with_run_owner(owner.clone());
        if let Some(budget) = budget_usd {
            executor = executor.with_cost_tracker(CostTracker::new(Some(budget), 100));
        }
        Self {
            executor,
            registry,
            owner,
            tracer,
            calls,
            entered,
            dropped,
        }
    }
}

// ── Programs ─────────────────────────────────────────────────────────────────

/// An agent pool whose worker handler spawns a child: the pool call resolves as
/// soon as the handler returns, while the child keeps working (#631).
const AGENT_POOL_SPAWNS_CHILD: &str = r#"use
  llm.reason

agent child
  on start
    result = reason "child probe"
    say "child-finished"

agent Worker
  on run
    spawn child as "c"
    say "worker-finished"
    give "worker answer"

pool workers
  workers: Worker * 1
  strategy: fastest

fn main
  result = workers.send("run", "probe")
  say "main-finished"
"#;

/// An agent pool with a fallback: a refused call must run neither.
const AGENT_POOL_WITH_FALLBACK: &str = r#"use
  llm.reason

agent Worker
  on run
    result = reason "worker probe"
    say "worker-ran"
    give "worker answer"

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
"#;

/// A parent runs the pool, then spawns an agent whose call crosses the run
/// budget: the pool worker's child is still parked when the run stops.
const AGENT_POOL_UNDER_AN_OUTER_TERMINAL_ERROR: &str = r#"use
  llm.reason

agent child
  on start
    result = reason "child probe"
    say "child-finished"

agent crosser
  on start
    result = reason "crossing probe"
    say "crosser-finished"

agent Worker
  on run
    spawn child as "c"
    say "worker-spawned"
    give "worker answer"

agent Parent
  on start
    result = workers.send("run", "probe")
    spawn crosser as "x"
    say "parent-finished"

pool workers
  workers: Worker * 1
  strategy: fastest

fn main
  spawn Parent as "p"
  say "main-finished"
"#;

/// A task pool whose worker spawns a child in its own body: a task worker has
/// no handler context, so the child runs inside the worker's call.
const TASK_POOL_SPAWNS_CHILD: &str = r#"use
  llm.reason

agent child
  on start
    result = reason "child probe"
    say "child-finished"
    give "child answer"

task Worker
  needs input: Text
  gives Text
  do
    spawn child as "c"
    say "worker-ran"
    give "worker answer"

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
  result = workers("run", "probe")
  say "main-finished"
"#;

// ── #631: the run waits for a pool worker's child ────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_worker_child_is_registered_and_the_run_waits_for_it() {
    let child_gate = Arc::new(Notify::new());
    let Harness {
        executor,
        registry,
        owner,
        tracer,
        calls,
        mut entered,
        dropped: _,
    } = Harness::new(
        AGENT_POOL_SPAWNS_CHILD,
        vec![("child probe", child_gate.clone())],
        None,
    );

    let runner = executor.clone();
    let run = tokio::spawn(async move { runner.run().await });
    let gate = async {
        // The child of the pool worker's handler is parked in its call.
        let prompt = entered
            .recv()
            .await
            .expect("the worker's child must reach its provider");
        assert!(prompt.contains("child probe"), "unexpected call: {prompt}");
        // The pool resolved and `fn main` finished while the child worked.
        wait_for_say(&tracer, "main-finished").await;
        // #631: the child is the run's, not a fire-and-forget task.
        assert!(
            !registry.read().await.find_by_name("child").is_empty(),
            "the pool worker's child must be registered in the run's registry"
        );
        child_gate.notify_one();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, gate) })
            .await
            .expect("the run must return once the child is released");
    result
        .expect("the run task must not panic")
        .expect("the run must succeed");

    let lines = executor.outputs();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the worker's child calls the provider"
    );
    assert!(
        lines.iter().any(|line| line == "child-finished"),
        "run() returned before the pool worker's child finished: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must have finished: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_worker_child_budget_error_fails_the_run() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        mut entered,
        dropped: _,
    } = Harness::new(AGENT_POOL_SPAWNS_CHILD, vec![], Some(0.001));

    let err = executor
        .run()
        .await
        .expect_err("the worker's child must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the child's call is the one that crosses"
    );
    let prompt = entered
        .try_recv()
        .expect("the child's call must reach the provider");
    assert!(prompt.contains("child probe"), "unexpected call: {prompt}");
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-finished"),
        "the crossing call must not publish a result: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outer_terminal_error_aborts_the_pool_workers_child() {
    let child_gate = Arc::new(Notify::new());
    let crosser_gate = Arc::new(Notify::new());
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        mut entered,
        mut dropped,
    } = Harness::new(
        AGENT_POOL_UNDER_AN_OUTER_TERMINAL_ERROR,
        vec![
            ("child probe", child_gate),
            ("crossing probe", crosser_gate.clone()),
        ],
        Some(0.001),
    );

    let runner = executor.clone();
    let run = tokio::spawn(async move { runner.run().await });
    let gate = async {
        // Park the worker's child before the crosser is allowed to cross, so
        // the stop always finds the child held.
        loop {
            let prompt = entered
                .recv()
                .await
                .expect("a call must reach the provider");
            if prompt.contains("child probe") {
                break;
            }
        }
        crosser_gate.notify_one();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, gate) })
            .await
            .expect("the run must stop on the crosser's budget error");
    let err = result
        .expect("the run task must not panic")
        .expect_err("the outer budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the crosser and the child each call the provider"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must unregister everything the run owned"
    );
    // The parked child was aborted, not left held.
    dropped
        .try_recv()
        .expect("the worker's child must be aborted, never completed");
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-finished"),
        "the child must not complete: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "worker-spawned"),
        "the worker must have spawned the child: {lines:?}"
    );
}

// ── Decision 15: a stopped run runs no worker and no fallback ────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_owner_refuses_an_agent_pool_before_any_worker_or_fallback() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        entered: _,
        dropped: _,
    } = Harness::new(AGENT_POOL_WITH_FALLBACK, vec![], None);
    owner.seal();

    let err = executor
        .run()
        .await
        .expect_err("a sealed owner must refuse the pool call");
    assert!(
        matches!(err, RuntimeError::PoolError(_)),
        "unexpected error: {err:?}"
    );
    assert!(
        err.to_string()
            .contains("pool 'workers': refused, the run is stopping"),
        "unexpected error: {err}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no worker may reach the provider"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "worker-ran"),
        "no worker may run: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "fallback-ran"),
        "the fallback must not run after a refusal: {lines:?}"
    );
}

// ── The same shapes for a task pool ──────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_pool_worker_child_finishes_inside_the_call() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        mut entered,
        dropped: _,
    } = Harness::new(TASK_POOL_SPAWNS_CHILD, vec![], None);

    executor
        .run()
        .await
        .expect("the task pool and its inline child must succeed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let prompt = entered
        .try_recv()
        .expect("the child's call must reach the provider");
    assert!(prompt.contains("child probe"), "unexpected call: {prompt}");
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "child-finished"),
        "the task worker's child runs inside the call: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must have finished: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_pool_worker_child_budget_error_fails_the_run() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        entered: _,
        dropped: _,
    } = Harness::new(TASK_POOL_SPAWNS_CHILD, vec![], Some(0.001));

    let err = executor
        .run()
        .await
        .expect_err("the worker's child must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_owner_refuses_a_task_pool_before_any_worker_or_fallback() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        entered: _,
        dropped: _,
    } = Harness::new(TASK_POOL_SPAWNS_CHILD, vec![], None);
    owner.seal();

    let err = executor
        .run()
        .await
        .expect_err("a sealed owner must refuse the pool call");
    assert!(
        matches!(err, RuntimeError::PoolError(_)),
        "unexpected error: {err:?}"
    );
    assert!(
        err.to_string()
            .contains("pool 'workers': refused, the run is stopping"),
        "unexpected error: {err}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no worker may reach the provider"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "worker-ran"),
        "no worker may run: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "fallback-ran"),
        "the fallback must not run after a refusal: {lines:?}"
    );
}

// ── #664: a pool waits for its aborted workers before returning ──────────────

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Kills any leaked worker command if the test fails before its assertion.
#[cfg(unix)]
struct PidCleanup(Vec<u32>);

#[cfg(unix)]
impl Drop for PidCleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            if pid_alive(*pid) {
                let _ = std::process::Command::new("kill")
                    .arg("-9")
                    .arg(pid.to_string())
                    .status();
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn fastest_pool_returns_after_aborted_command_workers_have_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().display().to_string().replace('\\', "/");
    let src = format!(
        r#"agent Worker
  on run
    result = command ["sh", "-c", "echo $$ > {path}/pid.$$; while [ $(ls {path}/pid.* 2>/dev/null | wc -l) -lt 3 ]; do :; done; mkdir {path}/won 2>/dev/null && exit 0; exec sleep 600"]
    give "worker answer"

pool workers
  workers: Worker * 3
  strategy: fastest

fn main
  result = workers.send("run", "probe")
  say "main-finished"
"#
    );
    let Harness {
        executor,
        registry: _,
        owner: _,
        tracer: _,
        calls: _,
        entered: _,
        dropped: _,
    } = Harness::new(&src, vec![], None);

    tokio::time::timeout(Duration::from_secs(10), executor.run())
        .await
        .expect("the pool run must return")
        .expect("the pool run must succeed");

    let mut pids = Vec::new();
    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let name = entry.expect("dir entry").file_name();
        if let Some(pid) = name.to_string_lossy().strip_prefix("pid.") {
            pids.push(pid.parse::<u32>().expect("pid in filename"));
        }
    }
    assert_eq!(
        pids.len(),
        3,
        "every worker must record its pid before the pool returns: {pids:?}"
    );
    let _cleanup = PidCleanup(pids.clone());
    for pid in pids {
        assert!(
            !pid_alive(pid),
            "worker command process {pid} is still alive after the pool returned"
        );
    }
}
