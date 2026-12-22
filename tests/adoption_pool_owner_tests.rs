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

/// A `MockProvider` behind a gate and a call counter: the test decides when a
/// call returns, and can prove whether a call happened at all.
struct GatedMock {
    name: String,
    inner: MockProvider,
    gated: bool,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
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
        let _ = self.entered.send(());
        if self.gated {
            self.release.notified().await;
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
    entered: mpsc::UnboundedReceiver<()>,
    release: Arc<Notify>,
}

impl Harness {
    /// `gated` parks every provider call until the test releases it. A budget
    /// gives the mock a price, so the first call crosses it.
    fn new(src: &str, gated: bool, budget_usd: Option<f32>) -> Self {
        let tracer = Tracer::with_capture();
        let mut mock = MockProvider::new("mock");
        if budget_usd.is_some() {
            mock = mock.with_cost(Some(1.0), Some(1.0));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(GatedMock {
                name: "mock".to_string(),
                inner: mock,
                gated,
                calls: calls.clone(),
                entered: entered_tx,
                release: release.clone(),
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
            release,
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

// ── #631: the run waits for a pool worker's child ────────────────────────────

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_worker_child_is_registered_and_the_run_waits_for_it() {
    let Harness {
        executor,
        registry,
        owner,
        tracer,
        calls,
        mut entered,
        release,
    } = Harness::new(AGENT_POOL_SPAWNS_CHILD, true, None);

    let runner = executor.clone();
    let run = tokio::spawn(async move { runner.run().await });
    let gate = async {
        // The child of the pool worker's handler is parked in its call.
        entered
            .recv()
            .await
            .expect("the worker's child must reach its provider");
        // The pool resolved and `fn main` finished while the child worked.
        wait_for_say(&tracer, "main-finished").await;
        // #631: the child is the run's, not a fire-and-forget task.
        assert!(
            !registry.read().await.find_by_name("child").is_empty(),
            "the pool worker's child must be registered in the run's registry"
        );
        release.notify_one();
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

// ── Decision 15: a stopped run runs no worker and no fallback ────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_owner_refuses_a_pool_call_before_any_worker_or_fallback() {
    let Harness {
        executor,
        registry: _,
        owner,
        tracer: _,
        calls,
        entered: _,
        release: _,
    } = Harness::new(AGENT_POOL_WITH_FALLBACK, false, None);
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
