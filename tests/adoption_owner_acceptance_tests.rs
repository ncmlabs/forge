// Acceptance tests for run ownership (#656): plan acceptance items 3, 6 and 8.
// Tests only. Synchronization uses channels, Notify, FIFOs and paused time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{AgentDecl, Program, ScheduleMode, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::AgentBlueprint;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn agent_decl(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("source must declare the agent")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn blueprint_from(
    program: &Program,
    agent: &str,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
) -> AgentBlueprint {
    AgentBlueprint {
        decl: agent_decl(program, agent),
        states: None,
        program: program.clone(),
        registry: providers,
        tracer: Some(tracer.clone()),
        skill_executor: None,
        shared_knowledge_store: None,
    }
}

fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = ForgeStorage::open(&dir.path().join("owner.redb")).expect("open storage");
    (dir, Arc::new(storage))
}

// ── (3) correlation path: a held emit publishes nothing after stop ───────────

const CORRELATION_SRC: &str = r#"event Inbound
  thread_ts: Text

agent specialist
  subscribe Inbound
  on Inbound(thread_ts: Text)
    say "specialist-handled"

fn main
  emit Inbound(thread_ts: "T1")
  say "main-done"
"#;

/// Guards decision 7 on the correlation path: the emit is held after
/// `AgentLifecycle::rehydrate_or_spawn` and before publication by the bus
/// write guard; the owner stops while it is held. Releasing the guard resumes
/// the emit after the stop, which must publish nothing to a foreign subscriber
/// and must leave no owned instance registered.
#[tokio::test]
async fn held_correlation_emit_publishes_nothing_after_stop() {
    let program = parse_program(CORRELATION_SRC);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (_dir, storage) = temp_storage();
    storage
        .upsert_correlation("specialist", "thread_ts", "T1", "specialist")
        .expect("seed correlation row");
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let providers = mock_providers();
    let blueprint = blueprint_from(&program, "specialist", providers.clone(), &tracer);
    let lifecycle = Arc::new(
        AgentLifecycle::new(
            Arc::new(HashMap::from([("specialist".to_string(), blueprint)])),
            registry.clone(),
            bus.clone(),
            None,
            None,
        )
        .with_run_owner(owner.clone()),
    );
    let handle = lifecycle
        .rehydrate_or_spawn("specialist")
        .await
        .expect("rehydrated specialist");
    assert!(!handle.was_already_live);
    assert!(owner.owned_instances().contains(&handle.instance_id));

    let driver = CorrelationDriver::new(
        storage,
        vec![CorrelationRegistration {
            agent_alias: "specialist".into(),
            event_type: "Inbound".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: None,
        }],
    );
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_instance_registry(registry.clone())
        .with_run_owner(owner.clone())
        .with_correlation(driver, lifecycle);

    let mut foreign_rx = bus.write().await.subscribe("Inbound", "foreign", None);
    let bus_guard = bus.write().await;
    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tracer
            .captured_log()
            .iter()
            .any(|(name, _)| name == "correlation_hit")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("correlation hit must be recognised");
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        !run_task.is_finished(),
        "the emit must be held before publication"
    );
    assert!(
        registry.read().await.get(&handle.instance_id).is_some(),
        "the rehydrated instance must still be live before the stop"
    );

    let stop_task = tokio::spawn({
        let owner = owner.clone();
        let registry = registry.clone();
        let bus = bus.clone();
        async move {
            owner
                .stop(&registry, Some(&bus), Duration::from_secs(1))
                .await
        }
    });
    tokio::task::yield_now().await;
    drop(bus_guard);

    let outstanding = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("stop task")
        .expect("stop join");
    assert_eq!(outstanding, 0);
    let result = tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("run must return after the emit resumes")
        .expect("run join");
    assert!(result.is_ok(), "fn main run failed after stop: {result:?}");
    assert!(
        foreign_rx.try_recv().is_err(),
        "a stopped run's held correlation emit must publish nothing"
    );
    assert!(
        registry.read().await.get(&handle.instance_id).is_none(),
        "the owned instance must not be registered after the stop"
    );
    assert!(!owner.owned_instances().contains(&handle.instance_id));
    assert_eq!(
        bus.read().await.subscriber_count("Inbound"),
        1,
        "only the foreign subscriber must remain after the stop"
    );
}

// ── (6) pool fallback: a spawned chain is owned by the run ───────────────────

const FALLBACK_CHAIN_SRC: &str = r#"use
  llm.reason

agent grandchild
  on start
    result = reason "grandchild probe"
    say "grandchild-finished"
    give "grandchild answer"

agent child
  on start
    spawn grandchild as "g"
    say "child-spawned"

task Worker
  needs input: Text
  gives Text
  do
    broken = 1 / 0
    give "worker answer"

task Backup
  needs input: Text
  gives Text
  do
    spawn child as "c"
    say "fallback-finished"
    give "fallback answer"

pool workers
  workers: Worker * 1
  strategy: fastest
  fallback: Backup

fn main
  result = workers.send("run", "probe")
  say result
"#;

const FALLBACK_CHAIN_OUTER_ERROR_SRC: &str = r#"use
  llm.reason

agent grandchild
  on start
    result = reason "grandchild probe"
    say "grandchild-finished"

agent child
  on start
    spawn grandchild as "g"
    say "child-spawned"

agent crosser
  on start
    result = reason "crossing probe"
    say "crosser-finished"

agent Parent
  on start
    result = workers.send("run", "probe")
    spawn crosser as "x"
    say "parent-finished"

task Worker
  needs input: Text
  gives Text
  do
    broken = 1 / 0
    give "worker answer"

task Backup
  needs input: Text
  gives Text
  do
    spawn child as "c"
    say "fallback-finished"
    give "fallback answer"

pool workers
  workers: Worker * 1
  strategy: fastest
  fallback: Backup

fn main
  spawn Parent as "p"
  say "main-finished"
"#;

/// Reports, on drop, a gated call that was abandoned instead of answered.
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

/// A `MockProvider` behind per-prompt gates and counters.
struct GatedMock {
    inner: MockProvider,
    gates: Vec<(&'static str, Arc<Notify>)>,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedSender<String>,
    dropped: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl LLMProvider for GatedMock {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let prompt = req.prompt.clone();
        let _ = self.entered.send(prompt.clone());
        if let Some((_, gate)) = self.gates.iter().find(|(pat, _)| prompt.contains(*pat)) {
            let mut signal = DropSignal {
                tx: self.dropped.clone(),
                armed: true,
            };
            gate.notified().await;
            signal.armed = false;
        }
        self.inner.complete(req).await
    }
}

struct PoolHarness {
    executor: TaskExecutor,
    registry: SharedInstanceRegistry,
    owner: RunOwner,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedReceiver<String>,
    dropped: mpsc::UnboundedReceiver<()>,
}

impl PoolHarness {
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
        let mut executor = TaskExecutor::new(parse_program(src), Arc::new(providers), Some(tracer))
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
            calls,
            entered,
            dropped,
        }
    }
}

/// Guards the pool fallback path: the fallback task's detached chain
/// (child -> grandchild) is tracked by the run, so success waits for the
/// grandchild before `run()` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_success_waits_for_the_chain() {
    let grandchild_gate = Arc::new(Notify::new());
    let PoolHarness {
        executor,
        registry,
        owner,
        calls,
        mut entered,
        dropped: _,
    } = PoolHarness::new(
        FALLBACK_CHAIN_SRC,
        vec![("grandchild probe", grandchild_gate.clone())],
        None,
    );

    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    let prompt = tokio::time::timeout(Duration::from_secs(5), entered.recv())
        .await
        .expect("the grandchild must reach its provider")
        .expect("provider channel closed");
    assert!(
        prompt.contains("grandchild probe"),
        "unexpected call: {prompt}"
    );
    assert!(
        !registry.read().await.find_by_name("grandchild").is_empty(),
        "the grandchild must be registered in the run's registry"
    );
    assert!(
        !run_task.is_finished(),
        "run() must wait for the detached grandchild"
    );
    grandchild_gate.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("the run must return once the chain is released")
        .expect("run join");
    assert!(
        result.is_ok(),
        "the fallback chain must succeed: {result:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the grandchild calls the provider"
    );
    let lines = executor.outputs();
    for line in ["fallback-finished", "child-spawned", "grandchild-finished"] {
        assert!(
            lines.iter().any(|out| out == line),
            "missing output {line:?}: {lines:?}"
        );
    }
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

/// Guards the pool fallback path: a terminal `BudgetExceeded` raised by the
/// detached grandchild fails the run with that typed error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_grandchild_budget_error_fails_the_run() {
    let PoolHarness {
        executor,
        registry: _,
        owner,
        calls,
        mut entered,
        dropped: _,
    } = PoolHarness::new(FALLBACK_CHAIN_SRC, vec![], Some(0.001));

    let err = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the grandchild budget error must end the run")
        .expect_err("the grandchild's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let prompt = entered
        .try_recv()
        .expect("the grandchild's call must reach the provider");
    assert!(
        prompt.contains("grandchild probe"),
        "unexpected call: {prompt}"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "grandchild-finished"),
        "the crossing grandchild must not complete: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must unregister everything the run owned"
    );
}

/// Guards the pool fallback path: an outer terminal error stops the detached
/// chain and leaves no owned instance registered afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_is_stopped_by_an_outer_terminal_error() {
    let grandchild_gate = Arc::new(Notify::new());
    let crosser_gate = Arc::new(Notify::new());
    let PoolHarness {
        executor,
        registry,
        owner,
        calls,
        mut entered,
        mut dropped,
    } = PoolHarness::new(
        FALLBACK_CHAIN_OUTER_ERROR_SRC,
        vec![
            ("grandchild probe", grandchild_gate),
            ("crossing probe", crosser_gate.clone()),
        ],
        Some(0.001),
    );

    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    let gate_task = async {
        loop {
            let prompt = entered
                .recv()
                .await
                .expect("the grandchild must reach its provider");
            if prompt.contains("grandchild probe") {
                break;
            }
            assert!(
                prompt.contains("crossing probe"),
                "unexpected call: {prompt}"
            );
        }
        crosser_gate.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run_task, gate_task)
    })
    .await
    .expect("the outer budget error must stop the chain");
    let err = result
        .expect("run join")
        .expect_err("the outer budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the grandchild and the crosser each call the provider"
    );
    assert!(
        dropped.try_recv().is_ok(),
        "the held grandchild must be aborted, never completed"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "grandchild-finished"),
        "the stopped grandchild must not complete: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "fallback-finished"),
        "the fallback must have run: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must unregister everything the run owned"
    );
    let reg = registry.read().await;
    assert!(
        reg.find_by_name("grandchild").is_empty(),
        "the grandchild must not be registered after the stop"
    );
    assert!(
        reg.find_by_name("child").is_empty(),
        "the child must not be registered after the stop"
    );
}
