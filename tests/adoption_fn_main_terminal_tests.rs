// Regression tests for #623: a terminal error from a detached descendant fails
// a `fn main` run.
//
// Decisions 1 (the `fn main` run gets an instance registry), 2 (detached
// results are read while the body runs and after it), 3 (success waits for
// every descendant, budget or not), 4 (a terminal error aborts the descendants;
// a body error wins) and 5 (register, spawn and track are one section under the
// registry lock) are the contract. Order is established with the shared tracer
// and provider gates; timeouts only detect a hang.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use forge::runtime::command_manager::CommandManager;
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn pop_providers() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(MockProvider::new("mock")));
    Arc::new(registry)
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

/// True once the tracer saw a `say` of `text`. Every `say` — from `fn main`,
/// an inline parent or a detached child — emits this event, so a test can order
/// its own gates behind one program statement.
fn said(tracer: &Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, value)| name == "say" && value["text"].as_str() == Some(text))
}

async fn wait_for_say(tracer: &Tracer, text: &str) {
    // Bounded, and it sleeps instead of spinning so that a `start_paused`
    // test's timeout can fire instead of freezing virtual time (#655).
    tokio::time::timeout(Duration::from_secs(5), async {
        while !said(tracer, text) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for the run to say {text:?}"));
}

// ── Programs ────────────────────────────────────────────────────────────────

/// `fn main` spawns `parent` inline; `parent` spawns `worker` detached and
/// retires before the body ends. `worker` is the delayed descendant.
const FN_MAIN_DETACHED: &str = r#"use
  llm.reason

agent worker
  on start
    result = reason "worker probe"
    say "worker-finished"

agent parent
  on start
    spawn worker as "child"
    say "parent-finished"

fn main
  spawn parent as "p"
  say "main-finished"
"#;

/// `fn main` spawns `parent` inline; `parent` subscribes to an event that never
/// fires, so it never retires while its detached child works.
const FN_MAIN_PARENT_ALIVE: &str = r#"use
  llm.reason

event Never
  n: Number

agent worker
  on start
    result = reason "worker probe"
    say "worker-finished"

agent parent
  subscribe Never
  on start
    spawn worker as "child"
    say "parent-alive"

fn main
  spawn parent as "p"
  say "main-finished"
"#;

/// A two-level detached chain: `fn main` -> `parent` (inline) -> `worker`
/// (detached) -> `leaf` (detached). The body and `worker` finish before `leaf`.
const FN_MAIN_CHAIN: &str = r#"use
  llm.reason

agent leaf
  on start
    say "leaf-finished"

agent worker
  on start
    result = reason "worker probe"
    spawn leaf as "l"
    say "worker-finished"

agent parent
  on start
    spawn worker as "w"
    say "parent-finished"

fn main
  spawn parent as "p"
  say "main-finished"
"#;

// ── (a) a budget error after the parent and the body finished ───────────────

/// A priced provider that parks on a `Notify` per prompt label, so the test
/// decides when the call crosses the budget.
struct GatedProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    started: mpsc::UnboundedSender<String>,
    worker_release: Arc<Notify>,
    cost_usd: f32,
    tracer: Tracer,
    crossed_after_body: Arc<AtomicBool>,
}

#[async_trait]
impl LLMProvider for GatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.started.send(self.name.clone());
        self.worker_release.notified().await;
        // Record when the charge crosses the limit: only a release after the
        // body's last statement makes this true.
        self.crossed_after_body
            .store(said(&self.tracer, "main-finished"), Ordering::SeqCst);
        Ok(response(&self.name, "gated answer", self.cost_usd))
    }
}

/// One gated run: the executor plus the handles the test uses to order it.
struct GatedRun {
    executor: TaskExecutor,
    calls: Arc<AtomicUsize>,
    started: mpsc::UnboundedReceiver<String>,
    release: Arc<Notify>,
    tracker: Option<CostTracker>,
    crossed_after_body: Arc<AtomicBool>,
}

fn gated_executor(src: &str, cost_usd: f32, budget_usd: Option<f32>, tracer: &Tracer) -> GatedRun {
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let crossed_after_body = Arc::new(AtomicBool::new(false));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(GatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            started: started_tx,
            worker_release: release.clone(),
            cost_usd,
            tracer: tracer.clone(),
            crossed_after_body: crossed_after_body.clone(),
        }),
    );
    let tracker = budget_usd.map(|budget| CostTracker::new(Some(budget), 100));
    let mut executor = TaskExecutor::new(
        parse_program(src),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false);
    if let Some(ref tracker) = tracker {
        executor = executor.with_cost_tracker(tracker.clone());
    }
    GatedRun {
        executor,
        calls,
        started: started_rx,
        release,
        tracker,
        crossed_after_body,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_budget_after_the_parent_and_the_body_finished_fails_the_run() {
    let tracer = Tracer::with_capture();
    let GatedRun {
        executor,
        calls,
        started: mut started_rx,
        release,
        tracker,
        crossed_after_body,
    } = gated_executor(FN_MAIN_DETACHED, 2.0, Some(0.001), &tracer);
    let tracker = tracker.expect("a budget was configured");

    // The worker is parked inside the provider; release it only after the body
    // said its last line, which itself runs after the inline parent returned.
    let release_after_body = async {
        wait_for_say(&tracer, "main-finished").await;
        release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(executor.run(), release_after_body)
    })
    .await
    .expect("the run must not hang waiting for the gated descendant");

    let err = result.expect_err("the descendant's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the worker must call once");
    assert!(tracker.is_exhausted(), "the crossing call must be charged");
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "parent-finished"),
        "the parent must have run: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must have finished: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "worker-finished"),
        "the crossing child must not publish its result: {lines:?}"
    );
    // The gate proves the order: the charge crossed the limit only after the
    // body's last statement, which itself ran after the inline parent returned.
    assert!(
        crossed_after_body.load(Ordering::SeqCst),
        "the crossing call must finish after the body finished"
    );
    assert!(
        started_rx.try_recv().is_ok(),
        "the worker's call must reach the provider"
    );
    assert!(tracer
        .captured_log()
        .iter()
        .any(|(name, _)| name == "budget_exceeded"));
}

// ── (b) a budget error while the inline parent is still alive ───────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_budget_while_the_inline_parent_lives_fails_the_run() {
    let tracer = Tracer::with_capture();
    let GatedRun {
        executor,
        calls,
        started: mut started_rx,
        release,
        tracker,
        crossed_after_body: _,
    } = gated_executor(FN_MAIN_PARENT_ALIVE, 2.0, Some(0.001), &tracer);
    let tracker = tracker.expect("a budget was configured");
    // The parent blocks in its event loop waiting for `Never`, so it is alive
    // for the whole test.
    let executor = executor.with_event_bus(EventBus::new_shared(Some(tracer.clone())));

    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let run = executor.run();
        let gate = async {
            let label = started_rx
                .recv()
                .await
                .expect("the detached worker must reach the provider");
            assert_eq!(label, "mock");
            release.notify_one();
        };
        let (result, ()) = tokio::join!(run, gate);
        result
    })
    .await
    .expect("a descendant's budget error must end the run while its parent is alive");

    let err = outcome.expect_err("the descendant's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(tracker.is_exhausted());
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "parent-alive"),
        "the parent must have spawned the worker: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "worker-finished"),
        "the crossing child must not publish its result: {lines:?}"
    );
}

// ── (c) successful descendants finish before success ────────────────────────

async fn successful_chain(budget_usd: Option<f32>) {
    let tracer = Tracer::with_capture();
    let cost_usd = if budget_usd.is_some() { 1.0 } else { 0.0 };
    let GatedRun {
        executor,
        calls: _,
        started: _,
        release,
        tracker,
        crossed_after_body: _,
    } = gated_executor(FN_MAIN_CHAIN, cost_usd, budget_usd, &tracer);

    // The run is observed from outside: while the worker is parked in its
    // provider, a run that does not wait for its descendants has already
    // returned.
    let returned = Arc::new(AtomicBool::new(false));
    let returned_in_run = returned.clone();
    let runner = executor.clone();
    let run = tokio::spawn(async move {
        let result = runner.run().await;
        returned_in_run.store(true, Ordering::SeqCst);
        result
    });
    let gate = async {
        wait_for_say(&tracer, "main-finished").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !returned.load(Ordering::SeqCst),
            "the run returned while a descendant was still parked"
        );
        release.notify_one();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, gate) })
            .await
            .expect("a successful run must wait for its descendants and return");
    result
        .expect("the run task must not panic")
        .expect("successful descendants must not fail the run");

    let lines = executor.outputs();
    for expected in [
        "parent-finished",
        "main-finished",
        "worker-finished",
        "leaf-finished",
    ] {
        assert!(
            lines.iter().any(|line| line == expected),
            "`{expected}` is missing when run() returned: {lines:?}"
        );
    }
    if let Some(ref tracker) = tracker {
        assert!(
            tracker.summary().total_cost_usd > 0.0,
            "the worker's call must be charged: {:?}",
            tracker.summary()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_descendants_finish_before_success_without_a_budget() {
    successful_chain(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_descendants_finish_before_success_under_a_budget() {
    successful_chain(Some(100.0)).await;
}

// ── (d) terminal vs ordinary detached errors, without a budget ──────────────

async fn run_with_tracked_result(
    program_src: &str,
    result: Result<(), RuntimeError>,
) -> (Result<(), RuntimeError>, Vec<String>) {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let handle = tokio::spawn(async move { result });
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
    let owner = RunOwner::new();
    registry.write().await.track_detached(Some(&owner), handle);

    let executor = TaskExecutor::new(parse_program(program_src), pop_providers(), None)
        .with_stdout_echo(false)
        .with_instance_registry(registry)
        .with_run_owner(owner);
    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the run must not hang on a finished descendant")
        .map(|_| ());
    (outcome, executor.outputs())
}

#[tokio::test]
async fn detached_retry_limit_error_fails_the_run_without_a_budget() {
    let src = r#"fn main
  say "body-finished"
"#;
    let (outcome, lines) = run_with_tracked_result(
        src,
        Err(RuntimeError::RetryLimitExceeded {
            warden: "boss".to_string(),
            agent: "worker".to_string(),
            retries: 2,
            window: "10s".to_string(),
        }),
    )
    .await;
    let err = outcome.expect_err("a detached retry-limit error must fail the run");
    assert!(
        matches!(err, RuntimeError::RetryLimitExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        lines.iter().any(|line| line == "body-finished"),
        "the body's output must be kept: {lines:?}"
    );
}

#[tokio::test]
async fn detached_ordinary_error_does_not_fail_the_run() {
    let src = r#"fn main
  say "body-finished"
"#;
    let (outcome, lines) = run_with_tracked_result(
        src,
        Err(RuntimeError::LLMError("ordinary child failure".to_string())),
    )
    .await;
    assert!(
        outcome.is_ok(),
        "an ordinary detached error must not fail the run: {outcome:?}"
    );
    assert!(
        lines.iter().any(|line| line == "body-finished"),
        "the body's output must be kept: {lines:?}"
    );
}

/// Storage errors of detached children are terminal (#615): the run reports
/// the storage error even though the body finished first.
#[tokio::test]
async fn detached_storage_error_fails_the_run() {
    let src = r#"fn main
  say "body-finished"
"#;
    let (outcome, lines) = run_with_tracked_result(
        src,
        Err(RuntimeError::Storage {
            key: "agent:worker".to_string(),
            message: "disk unavailable".to_string(),
        }),
    )
    .await;
    let err = outcome.expect_err("a detached storage error must fail the run");
    assert!(
        matches!(
            &err,
            RuntimeError::Storage { key, .. } if key == "agent:worker"
        ),
        "unexpected error: {err:?}"
    );
    assert!(
        lines.iter().any(|line| line == "body-finished"),
        "the body's output must be kept: {lines:?}"
    );
}

/// #615: a detached child that fails with a storage error while its inline
/// parent is still alive ends the run.
#[tokio::test]
async fn detached_storage_error_while_the_inline_parent_lives_fails_the_run() {
    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let child = tokio::spawn(async move {
        let _ = release_rx.await;
        Err::<(), RuntimeError>(RuntimeError::Storage {
            key: "agent:worker:memory".to_string(),
            message: "disk unavailable".to_string(),
        })
    });
    let owner = RunOwner::new();
    registry.write().await.track_detached(Some(&owner), child);
    let executor = TaskExecutor::new(
        parse_program(
            r#"event Never
  n: Number

agent parent
  subscribe Never
  on start
    say "parent-alive"

fn main
  spawn parent as "p"
"#,
        ),
        pop_providers(),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry)
    .with_run_owner(owner)
    .with_event_bus(EventBus::new_shared(Some(tracer.clone())));
    let gate = async {
        while !said(&tracer, "parent-alive") {
            tokio::task::yield_now().await;
        }
        release_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(executor.run(), gate)
    })
    .await
    .expect("a child storage error must end the run while its parent is alive");
    let err = outcome.expect_err("the child storage error must fail the run");
    assert!(
        matches!(
            &err,
            RuntimeError::Storage { key, .. } if key == "agent:worker:memory"
        ),
        "unexpected error: {err:?}"
    );
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "parent-alive"),
        "the parent must have run: {lines:?}"
    );
}

/// #615: a detached child that fails with a storage error after its parent
/// and the body finished still ends the run.
#[tokio::test]
async fn detached_storage_error_after_the_parent_finished_fails_the_run() {
    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let child = tokio::spawn(async move {
        let _ = release_rx.await;
        Err::<(), RuntimeError>(RuntimeError::Storage {
            key: "agent:worker:memory".to_string(),
            message: "disk unavailable".to_string(),
        })
    });
    let owner = RunOwner::new();
    registry.write().await.track_detached(Some(&owner), child);
    let executor = TaskExecutor::new(
        parse_program(
            r#"agent parent
  on start
    say "parent-finished"

fn main
  spawn parent as "p"
  say "main-finished"
"#,
        ),
        pop_providers(),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry)
    .with_run_owner(owner);
    let gate = async {
        while !said(&tracer, "main-finished") {
            tokio::task::yield_now().await;
        }
        release_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(executor.run(), gate)
    })
    .await
    .expect("the run must wait for the child that finishes after the parent");
    let err = outcome.expect_err("the child storage error must fail the run");
    assert!(
        matches!(
            &err,
            RuntimeError::Storage { key, .. } if key == "agent:worker:memory"
        ),
        "unexpected error: {err:?}"
    );
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "parent-finished"),
        "the parent must have run: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must have finished: {lines:?}"
    );
}

/// Control: a detached budget error is still terminal.
#[tokio::test]
async fn detached_budget_error_still_fails_the_run() {
    let src = r#"fn main
  say "body-finished"
"#;
    let (outcome, lines) = run_with_tracked_result(
        src,
        Err(RuntimeError::BudgetExceeded {
            spent: 2.0,
            budget: 1.0,
        }),
    )
    .await;
    let err = outcome.expect_err("a detached budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        lines.iter().any(|line| line == "body-finished"),
        "the body's output must be kept: {lines:?}"
    );
}

/// Control: an aborted detached task is not a terminal error.
#[tokio::test]
async fn detached_aborted_task_does_not_fail_the_run() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let handle = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
    handle.abort();
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
    let owner = RunOwner::new();
    registry.write().await.track_detached(Some(&owner), handle);
    let executor = TaskExecutor::new(
        parse_program(
            r#"fn main
  say "body-finished"
"#,
        ),
        pop_providers(),
        None,
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry)
    .with_run_owner(owner);
    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("an aborted detached task must not hang the run");
    assert!(
        outcome.is_ok(),
        "an aborted detached task must not fail the run: {outcome:?}"
    );
    assert!(executor
        .outputs()
        .iter()
        .any(|line| line == "body-finished"));
}

// ── (e) CLI: single file and manifest ───────────────────────────────────────

fn run_forge(dir: &Path, args: &[&str], config: &Path) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args)
        .current_dir(dir)
        .env("FORGE_CONFIG", config)
        .env("HOME", dir)
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT");
    cmd.output().expect("run forge binary")
}

fn assert_budget_envelope(output: &std::process::Output, label: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{label}: stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{label}: bad JSON ({e}): {stdout}"));
    assert_eq!(doc["status"], "error", "{label}: {doc}");
    assert_eq!(doc["error"]["type"], "runtime", "{label}: {doc}");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("budget exceeded: spent $")),
        "{label}: unexpected error envelope: {doc}"
    );
    let lines = doc["data"]["output"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}: output array: {doc}"));
    for expected in ["parent-finished", "main-finished"] {
        assert!(
            lines.iter().any(|line| line == expected),
            "{label}: `{expected}` missing from the envelope: {doc}"
        );
    }
    let summary = doc["data"]["summary"]
        .as_object()
        .unwrap_or_else(|| panic!("{label}: summary object: {doc}"));
    assert!(
        summary["cost_usd"].as_f64().is_some_and(|cost| cost > 0.0),
        "{label}: the charge must be present: {doc}"
    );
}

/// The program lives under `static/`, which the example-validation manifest
/// discovery skips: an intentionally failing run is covered here, not as an
/// example.
fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/adoption/fn_main/static")
        .join(name)
}

#[test]
fn cli_single_file_descendant_budget_exits_one() {
    let program = fixture("project/main.forge");
    let config = fixture("descendant_budget.config.toml");
    let dir = tempfile::tempdir().expect("tempdir");
    let output = run_forge(
        dir.path(),
        &["run", "--json", program.to_str().expect("utf-8 path")],
        &config,
    );
    assert_budget_envelope(&output, "single file");
}

#[test]
fn cli_manifest_descendant_budget_exits_one() {
    let source = fixture("project");
    let config = fixture("descendant_budget.config.toml");
    let project = tempfile::tempdir().expect("tempdir");
    for name in ["forge.project.toml", "main.forge"] {
        std::fs::copy(source.join(name), project.path().join(name))
            .unwrap_or_else(|e| panic!("copy {name}: {e}"));
    }
    let output = run_forge(
        project.path(),
        &["run", "--json", "--manifest", "forge.project.toml"],
        &config,
    );
    assert_budget_envelope(&output, "manifest");
}

// ── (f) a child spawned while the run stops is not left running ─────────────

/// The `worker` spawns `leaf` while the run is stopping. `leaf` parks in its
/// provider, so the test can release it *after* `run()` returned: a child that
/// outlived the run would then publish `leaf-ran-after-stop`.
const FN_MAIN_STOP_RACE: &str = r#"use
  llm.reason

agent leaf
  on start
    result = reason "leaf probe"
    say "leaf-ran-after-stop"

agent worker
  on start
    result = reason "worker probe"
    spawn leaf as "l"
    say "worker-spawned"

agent failer
  on start
    result = reason "failer probe"
    say "failer-finished"

agent boss
  on start
    spawn worker as "w"
    spawn failer as "f"
    say "boss-finished"

fn main
  spawn boss as "b"
  say "main-finished"
"#;

struct LabelGatedProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    started: mpsc::UnboundedSender<String>,
    worker_release: Arc<Notify>,
    failer_release: Arc<Notify>,
    leaf_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for LabelGatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("failer") {
            "failer"
        } else if req.prompt.contains("leaf") {
            "leaf"
        } else {
            "worker"
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.started.send(label.to_string());
        match label {
            "failer" => self.failer_release.notified().await,
            "leaf" => self.leaf_release.notified().await,
            _ => self.worker_release.notified().await,
        }
        let cost = if label == "failer" { 2.0 } else { 0.0 };
        Ok(response(&self.name, "gated answer", cost))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_spawned_while_the_run_stops_is_not_left_running() {
    let tracer = Tracer::with_capture();
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let worker_release = Arc::new(Notify::new());
    let failer_release = Arc::new(Notify::new());
    let leaf_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(LabelGatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            started: started_tx,
            worker_release: worker_release.clone(),
            failer_release: failer_release.clone(),
            leaf_release: leaf_release.clone(),
        }),
    );

    // The run gets this registry, so the test can hold its lock while the stop
    // path and the worker's spawn statement contend for it.
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let tracker = CostTracker::new(Some(0.001), 100);
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_STOP_RACE),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_cost_tracker(tracker.clone())
    .with_instance_registry(registry.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            // Wait until both detached children are in flight.
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("a child must call the provider");
                seen.insert(label);
            }
            assert!(
                seen.contains("worker") && seen.contains("failer"),
                "{seen:?}"
            );

            // Hold the registry while the failer crosses the budget, then let
            // the worker reach its `spawn leaf` statement. The stop path and
            // the handoff now contend for the same lock.
            let guard = registry.write().await;
            failer_release.notify_one();
            worker_release.notify_one();
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(guard);
        };
        let run = async {
            let (result, ()) = tokio::join!(executor.run(), orchestrate);
            result
        };
        run.await
    })
    .await
    .expect("the run must stop on the failer's budget error");

    let err = outcome.expect_err("the failer's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    // The leaf either never left the spawn statement or was aborted inside it;
    // either way the two parked children made their calls.
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "worker and failer must call"
    );

    // A child that outlived the run is parked in its provider. Releasing it now
    // must produce nothing: `leaf-ran-after-stop` would mean an orphan.
    let settled = executor.outputs().len();
    leaf_release.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lines = executor.outputs();
    assert_eq!(
        lines.len(),
        settled,
        "a descendant ran after run() returned: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "leaf-ran-after-stop"),
        "a child spawned during the stop was left running: {lines:?}"
    );
}

// ── (i) the monitor never waits for the registry lock ───────────────────────

/// The body's own inline spawn needs the registry lock, and the test holds that
/// lock from outside, so the body's acquisition is queued first. The monitor
/// ticks while the body is not being polled: waiting for the lock there would
/// take it only behind the body's FIFO handoff, which the unpolled body never
/// claims, and the run would never return (#623 follow-up). Time is paused so
/// the tick happens before the guard is released (#635).
const FN_MAIN_INLINE_SPAWN: &str = r#"agent leaf
  on start
    say "leaf-alive"

fn main
  spawn leaf as "l"
  say "main-finished"
"#;

#[tokio::test(start_paused = true)]
async fn the_monitor_never_waits_for_the_registry_lock_while_the_body_is_unpolled() {
    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_INLINE_SPAWN),
        pop_providers(),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone());

    // Hold the lock across one monitor tick: the body queues on it, and the
    // monitor must not queue behind the body.
    let held = registry.write().await;
    let mut run = std::pin::pin!(executor.run());

    // The first poll parks the body on the held registry lock and arms the
    // monitor's poll interval.
    tokio::select! {
        biased;
        outcome = &mut run => {
            panic!("the run must not finish while the registry lock is held: {outcome:?}")
        }
        _ = std::future::ready(()) => {}
    }

    // Advance virtual time through exactly one monitor tick and poll the run
    // once to execute it while the guard is still held. If the monitor waits
    // for the lock here, the body is not polled again and the run cannot
    // complete after the guard is dropped.
    tokio::time::advance(Duration::from_millis(50)).await;
    tokio::select! {
        biased;
        outcome = &mut run => {
            panic!("the run must not finish while the registry lock is held: {outcome:?}")
        }
        _ = std::future::ready(()) => {}
    }
    drop(held);

    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run)
        .await
        .expect("the run must complete once the registry lock is released");

    assert!(outcome.is_ok(), "unexpected error: {:?}", outcome.err());
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must finish: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "leaf-alive"),
        "the spawned leaf must run: {lines:?}"
    );
}

// ── (h) `find` holds no registry guard across an await ──────────────────────

/// `find` resolves its alias with a provider call that takes 200 ms, four times
/// the run's 50 ms registry poll: an alias expression evaluated under the read
/// guard stops the monitor from ever taking the write lock, and the body — the
/// only future that could release the guard — is not polled while the monitor
/// waits (#623 follow-up).
const FN_MAIN_FIND_SLOW_ALIAS: &str = r#"use
  llm.reason

agent leaf
  on start
    say "leaf-alive"

fn main
  spawn leaf as "l"
  prompt = "alias probe"
  found = find "{reason prompt}"
  say "found {found.name} as {found.alias}"
"#;

/// Answers `reason` with the alias of the instance the test spawns, after a
/// delay that outlasts the run's registry poll.
struct SlowAliasProvider {
    name: String,
    caps: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    delay: Duration,
}

#[async_trait]
impl LLMProvider for SlowAliasProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        Ok(response(&self.name, "l", 0.0))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn find_evaluates_its_alias_without_holding_the_registry_lock() {
    let tracer = Tracer::with_capture();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(SlowAliasProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            delay: Duration::from_millis(200),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_FIND_SLOW_ALIAS),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false);

    // Without the fix the run never returns: the body parks on the alias call
    // holding the read guard, and the run polls it no more.
    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the run must complete while the alias expression is evaluated");
    assert!(outcome.is_ok(), "unexpected error: {:?}", outcome.err());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the alias expression calls the provider once"
    );
    let lines = executor.outputs();
    assert!(
        lines.iter().any(|line| line == "found leaf as l"),
        "the run must report the found instance: {lines:?}"
    );
}

// ── (g) a registered instance always has a spawned task ─────────────────────

/// The inline `failer` spawns `leaf` detached and then crosses the budget.
/// `leaf` is the only detached child, so every running tracked task is `leaf`:
/// a test that holds the registry lock can catch an instance whose task does
/// not exist — the state a parent cancelled between register and spawn leaves
/// behind (#623 follow-up).
const FN_MAIN_ONE_DETACHED: &str = r#"use
  llm.reason

agent leaf
  on start
    result = reason "leaf probe"
    say "leaf-ran-after-stop"

agent failer
  on start
    spawn leaf as "l"
    result = reason "failer probe"
    say "failer-finished"

fn main
  spawn failer as "f"
  say "main-finished"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registered_child_instance_always_has_a_spawned_task() {
    let tracer = Tracer::with_capture();
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let worker_release = Arc::new(Notify::new());
    let failer_release = Arc::new(Notify::new());
    let leaf_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(LabelGatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: calls.clone(),
            started: started_tx,
            worker_release: worker_release.clone(),
            failer_release: failer_release.clone(),
            leaf_release: leaf_release.clone(),
        }),
    );
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let tracker = CostTracker::new(Some(0.001), 100);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_ONE_DETACHED),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_cost_tracker(tracker.clone())
    .with_instance_registry(registry.clone())
    .with_run_owner(owner.clone());

    // Take the registry lock before `run()` is polled for the first time, so
    // the run's own acquisitions queue behind this test instead of racing it.
    // Every look at the registry below happens under that lock: an instance
    // seen here already owns a task, because register, spawn and track are one
    // section of the parent's work.
    let held = registry.write().await;
    let wait_registry = registry.clone();
    let (outcome, leaf_started) = tokio::time::timeout(Duration::from_secs(15), async {
        let owner = owner;
        let orchestrate = async move {
            let mut guard = held;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if guard.find_by_alias("l").is_some() {
                    let running = guard.detached_running(Some(&owner));
                    assert!(
                        running >= 1,
                        "the leaf is registered with no task that owns it \
                         ({running} tracked tasks are running)"
                    );
                    break;
                }
                // Release and re-request without awaiting in between: the
                // parent's next acquisition queues behind this test, so a lock
                // release by the parent hands the guard straight back here
                // with the parent parked on its following step.
                drop(guard);
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the leaf was never registered"
                );
                guard = wait_registry.write().await;
                tokio::task::yield_now().await;
            }
            drop(guard);

            // The leaf's task must reach its provider before the stop, so
            // "ran" is decidable once the run returned.
            let started = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(label) = started_rx.recv().await {
                    if label == "leaf" {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            assert!(started, "the spawned leaf never called the provider");
            failer_release.notify_one();
            started
        };
        let run = async {
            let (result, started) = tokio::join!(executor.run(), orchestrate);
            (result, started)
        };
        run.await
    })
    .await
    .expect("the run must stop on the parent's budget error");

    let err = outcome.expect_err("the parent's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the leaf and its parent call once each"
    );
    // Registered and ran are the same event: the spawn section registers and
    // spawns under one lock, so the registry never held an instance of a child
    // that never ran (checked above while the run was live). After the stop the
    // run has unregistered the child it owned: that was the leak (#639).
    let leaf_registered = registry.read().await.find_by_alias("l").is_some();
    assert!(
        leaf_started,
        "the leaf must have reached its provider before the stop"
    );
    assert!(
        !leaf_registered,
        "the stop must not leave the child it owned registered"
    );

    // A child that outlived the run is parked in its provider. Releasing it now
    // must produce nothing: `leaf-ran-after-stop` would mean an orphan.
    let settled = executor.outputs().len();
    leaf_release.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lines = executor.outputs();
    assert_eq!(
        lines.len(),
        settled,
        "a descendant ran after run() returned: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line == "leaf-ran-after-stop"),
        "a child spawned during the stop was left running: {lines:?}"
    );
}

// ── (j) a spawn that reaches admission after the stop began is refused ──────

/// `fn main` -> `boss` (inline) -> `parent` and `failer` (detached). `parent`
/// parks inside its provider call; `failer` crosses the budget when released,
/// which starts the run's terminal stop. The park is a synchronous section
/// inside the parent's poll, so the abort cannot end the task before the parent
/// reaches its `spawn child` statement — the only way a spawner is still alive
/// once the owner is sealed (plan decision 3). That statement must refuse it:
/// nothing registered, nothing subscribed, nothing started.
const FN_MAIN_POLL_HELD_PARENT: &str = r#"use
  llm.reason

event Never
  n: Number

agent child
  subscribe Never
  on start
    result = reason "child probe"
    say "child-ran"

agent failer
  on start
    result = reason "failer probe"
    say "failer-finished"

agent parent
  subscribe Never
  on start
    result = reason "parent probe"
    spawn child as "c"
    say "parent-spawned"

agent boss
  on start
    spawn parent as "p"
    spawn failer as "f"
    say "boss-finished"

fn main
  spawn boss as "b"
  say "main-finished"
"#;

/// Holds the parent inside its current poll on a std channel the test releases,
/// and gates the failer's budget-crossing call on a `Notify`.
struct PollHeldProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    park: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    failer_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for PollHeldProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("parent probe") {
            "parent"
        } else if req.prompt.contains("failer probe") {
            "failer"
        } else {
            "other"
        };
        let _ = self.started.send(label.to_string());
        match label {
            // The parent's call is already admitted and costs nothing, so it
            // returns normally once released even though the budget is spent.
            "parent" => {
                let _ = self.park.lock().unwrap_or_else(|e| e.into_inner()).recv();
                Ok(response(&self.name, "held answer", 0.0))
            }
            "failer" => {
                self.failer_release.notified().await;
                Ok(response(&self.name, "budget answer", 2.0))
            }
            _ => Ok(response(&self.name, "free answer", 0.0)),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_spawned_after_the_terminal_stop_began_is_refused() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (park_tx, park_rx) = std::sync::mpsc::channel();
    let failer_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(PollHeldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            park: std::sync::Mutex::new(park_rx),
            failer_release: failer_release.clone(),
        }),
    );
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_POLL_HELD_PARENT),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_cost_tracker(CostTracker::new(Some(0.001), 100))
    .with_instance_registry(registry.clone())
    .with_event_bus(bus.clone())
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            // Wait until the parent is inside its provider call, then cross the
            // budget. The parent stays inside its poll until the owner is
            // sealed: releasing it earlier would let it spawn before the stop.
            loop {
                let label = started_rx
                    .recv()
                    .await
                    .expect("the parent must reach its provider");
                if label == "parent" {
                    break;
                }
            }
            failer_release.notify_one();
            while !owner.is_stopped() {
                tokio::task::yield_now().await;
            }
            park_tx.send(()).expect("the parent is parked");
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the descendant's budget error must end the run");

    let err = outcome.expect_err("the descendant's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );

    // The refusal left nothing behind: no instance, no subscription, no output.
    let instances = registry.read().await.find_all();
    assert!(
        instances.is_empty(),
        "the stopped run left instances registered: {instances:?}"
    );
    let subscriptions = bus.read().await.subscription_info();
    assert!(
        subscriptions.is_empty(),
        "the refused child left a subscription: {subscriptions:?}"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-ran"),
        "the refused child ran: {lines:?}"
    );

    // The parent got past its park and into the spawn statement: its handler
    // ended in an error, and the refusal is the only error it can meet there.
    let parent_failed = tracer.captured_log().iter().any(|(name, value)| {
        name == "HandlerCompleted"
            && value["agent"].as_str() == Some("parent")
            && value["status"].as_str() == Some("error")
    });
    assert!(
        parent_failed,
        "the parent's handler must end at the refused spawn"
    );
}

/// `fn main` -> `boss` (inline) -> `parent` (detached). The body waits in its
/// own provider call, so the test can park the parent in the child's admission
/// (holding the registry guard, queued on the bus the test holds) before the
/// body fails and the run turns terminal. The stop must not wait for that
/// guard: sealing the owner aborts the queued creator, so the guard comes free
/// inside the stop's own deadline.
const FN_MAIN_QUEUED_ADMISSION: &str = r#"use
  llm.reason

event Never
  n: Number

agent child
  subscribe Never
  on start
    result = reason "child probe"
    say "child-ran"

agent parent
  subscribe Never
  on start
    result = reason "parent probe"
    spawn child as "c"
    say "parent-spawned"

agent boss
  on start
    spawn parent as "p"
    say "boss-finished"

fn main
  spawn boss as "b"
  held = reason "body gate"
  broken = 1 / 0
  say "main-finished"
"#;

/// Releases the parent's provider call and the body's, and gives the child one
/// that never runs: the parent's call is released after the test has taken the
/// bus, the body's when the parent is queued in admission.
struct AdmissionQueuedProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    parent_release: Arc<Notify>,
    body_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for AdmissionQueuedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("parent probe") {
            "parent"
        } else if req.prompt.contains("body gate") {
            "body"
        } else {
            "other"
        };
        let _ = self.started.send(label.to_string());
        match label {
            "parent" => {
                self.parent_release.notified().await;
                Ok(response(&self.name, "held answer", 0.0))
            }
            "body" => {
                self.body_release.notified().await;
                Ok(response(&self.name, "body answer", 0.0))
            }
            _ => Ok(response(&self.name, "free answer", 0.0)),
        }
    }
}

/// A creator queued in admission holds the registry guard while it waits for the
/// bus. `stop_run` must not wait for that guard before the owner is sealed: it
/// seals first, which aborts the queued creator, so the run returns the terminal
/// error it already had and nothing of the child's admission survives.
///
/// The test runs on a current-thread runtime with paused time: the run, the
/// queued admission and the orchestration then make progress cooperatively, and
/// the stop is bounded by a deadline, so virtual time is enough to catch a stop
/// that would otherwise wait for the bus to be released.
#[tokio::test(start_paused = true)]
async fn the_stop_is_bounded_while_a_creator_holds_the_registry_guard() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let parent_release = Arc::new(Notify::new());
    let body_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(AdmissionQueuedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            parent_release: parent_release.clone(),
            body_release: body_release.clone(),
        }),
    );
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_QUEUED_ADMISSION),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_event_bus(bus.clone())
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        let orchestrate = async {
            loop {
                let label = started_rx
                    .recv()
                    .await
                    .expect("the parent must reach its provider");
                if label == "parent" {
                    break;
                }
            }
            // Hold the bus first: the parent's admission for the child takes the
            // registry guard and queues on the bus, and stays queued because the
            // test keeps the bus until the run has returned.
            let bus_guard = bus.write().await;
            parent_release.notify_one();
            // The registry guard is held for as long as the parent is queued: the
            // monitor takes it only inside one synchronous poll, so a run of
            // consecutive holds can only be the parent's.
            let mut held = 0;
            while held < 10 {
                held = if registry.try_write().is_err() {
                    held + 1
                } else {
                    0
                };
                tokio::task::yield_now().await;
            }
            // Now the body fails, so the run turns terminal while the creator
            // is still queued.
            body_release.notify_one();
            bus_guard
        };
        let (result, bus_guard) = tokio::join!(executor.run(), orchestrate);
        (result, bus_guard)
    })
    .await
    .expect("the stop must not wait for the registry a queued creator holds");

    let (result, bus_guard) = outcome;
    let err = result.expect_err("the body's failure must fail the run");
    assert!(
        matches!(err, RuntimeError::DivisionByZero),
        "unexpected error: {err:?}"
    );

    // Releasing the bus is all that is left of the queued admission: the stop
    // had already cancelled it.
    drop(bus_guard);
    let mut released = 0;
    while released < 10 {
        released = if registry.try_write().is_ok() {
            released + 1
        } else {
            0
        };
        tokio::task::yield_now().await;
    }
    assert_eq!(
        owner.running(),
        0,
        "the stop must have ended every task of the run"
    );
    let instances = registry.read().await.find_all();
    assert!(
        !instances
            .iter()
            .any(|info| info.alias.as_deref() == Some("c")),
        "the cancelled admission left an instance: {instances:?}"
    );
    let subscriptions = bus.read().await.subscription_info();
    assert!(
        !subscriptions.iter().any(|info| info.agent_id == "child"),
        "the cancelled admission left a subscription: {subscriptions:?}"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-ran"),
        "the child whose admission was cancelled ran: {lines:?}"
    );
}

/// `fn main` -> `boss` (inline) -> `parent` (detached). The parent parks in its
/// provider call, then is cancelled inside its own spawn statement. No sibling
/// can fail, so the run's own completion is the second observable that the
/// cancellation left nothing behind.
const FN_MAIN_CANCELLED_CREATOR: &str = r#"use
  llm.reason

event Never
  n: Number

agent child
  subscribe Never
  on start
    result = reason "child probe"
    say "child-ran"

agent parent
  subscribe Never
  on start
    result = reason "parent probe"
    spawn child as "c"
    say "parent-spawned"

agent boss
  on start
    spawn parent as "p"
    say "boss-finished"

fn main
  spawn boss as "b"
  say "main-finished"
"#;

// ── (j2) a creator cancelled inside admission leaves nothing ────────────────

/// The same program as (j), released at a different point: the test holds the
/// bus write guard, so the parent reaches admission, takes the registry guard
/// and queues on the bus guard. The run is sealed *there*, which is the
/// cancellation a stop performs first (`RunOwner::stop` seals before it takes
/// any lock). The abort lands on that await, before the parent could subscribe
/// or register anything, so the child it was about to create has no instance,
/// no subscription, and never reaches its provider.
///
/// Sealing directly is the only way to land the cancellation inside the
/// section: a stop reaches `seal` only after it has taken the registry write
/// guard, which the waiting creator itself holds until it is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_cancelled_while_waiting_for_admission_leaves_no_subscription() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (park_tx, park_rx) = std::sync::mpsc::channel();
    let failer_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(PollHeldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            park: std::sync::Mutex::new(park_rx),
            failer_release: failer_release.clone(),
        }),
    );
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_CANCELLED_CREATOR),
        Arc::new(providers),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_event_bus(bus.clone())
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            loop {
                let label = started_rx
                    .recv()
                    .await
                    .expect("the parent must reach its provider");
                if label == "parent" {
                    break;
                }
            }
            // Hold the bus: the parent's admission queues on it, keeping the
            // registry guard it took first.
            let bus_guard = bus.write().await;
            park_tx.send(()).expect("the parent is parked");
            // The registry guard is held for as long as the parent is queued:
            // the monitor takes it only inside one synchronous poll, so a run
            // of consecutive holds can only be the parent's.
            let mut held = 0;
            while held < 10 {
                held = if registry.try_write().is_err() {
                    held + 1
                } else {
                    0
                };
                tokio::task::yield_now().await;
            }
            // The parent subscribed to `Never` at its own admission while the
            // child, still queued, has not: a second subscriber would be the
            // leak this test is about.
            assert_eq!(
                bus_guard.subscriber_count("Never"),
                1,
                "the parent's own subscription must be on the bus"
            );
            // Seal while the parent waits: the abort cancels its task at the
            // bus guard, before it subscribes or registers.
            owner.seal();
            drop(bus_guard);
            // The registry guard is free again only once the cancelled task was
            // dropped, so nothing of the child's admission survives.
            let mut released = 0;
            while released < 10 {
                released = if registry.try_write().is_ok() {
                    released + 1
                } else {
                    0
                };
                tokio::task::yield_now().await;
            }
            let instances = registry.read().await.find_all();
            assert!(
                !instances
                    .iter()
                    .any(|info| info.alias.as_deref() == Some("c")),
                "the cancelled admission left an instance: {instances:?}"
            );
            // The child declares the same `subscribe Never` as the parent: a
            // leaked admission would show up here under the child's name.
            let subscriptions = bus.read().await.subscription_info();
            assert!(
                !subscriptions.iter().any(|info| info.agent_id == "child"),
                "the cancelled admission left a subscription: {subscriptions:?}"
            );
            // Only the parent's call reached the provider (read above); a child
            // that got as far as its own provider call would show up here.
            assert!(
                started_rx.try_recv().is_err(),
                "the child whose spawn was cancelled reached its provider"
            );
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the run must end once the cancelled descendant is gone");

    // A cancelled descendant is not an error: the body and the run finish.
    assert!(
        outcome.is_ok(),
        "the run must still complete: {:?}",
        outcome.err()
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-ran"),
        "the child whose spawn was cancelled ran: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "main-finished"),
        "the body must finish: {lines:?}"
    );
    let subscriptions = bus.read().await.subscription_info();
    assert!(
        !subscriptions.iter().any(|info| info.agent_id == "child"),
        "the cancelled admission left a subscription: {subscriptions:?}"
    );
}

// ── (k) a terminal stop leaves no instance and no subscription ──────────────

/// The `FN_MAIN_PARENT_ALIVE` shape with an event bus attached: the inline
/// parent is subscribed and registered, its detached child fails the run, and
/// after the stop neither the parent nor the child is registered or subscribed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_stop_leaves_no_instance_or_subscription_for_the_run() {
    let tracer = Tracer::with_capture();
    let GatedRun {
        executor,
        calls,
        started: mut started_rx,
        release,
        tracker,
        crossed_after_body: _,
    } = gated_executor(FN_MAIN_PARENT_ALIVE, 2.0, Some(0.001), &tracer);
    let tracker = tracker.expect("a budget was configured");
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let executor = executor
        .with_instance_registry(registry.clone())
        .with_event_bus(bus.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let release_worker = async {
            let label = started_rx
                .recv()
                .await
                .expect("the detached worker must reach the provider");
            assert_eq!(label, "mock");
            // While the run is live the inline parent is registered and
            // subscribed: the empty assertions after the stop are not vacuous.
            assert!(
                registry.read().await.find_by_alias("p").is_some(),
                "the inline parent must be registered while the run is live"
            );
            let live = bus.read().await.subscription_info();
            assert!(
                live.iter().any(|info| info.agent_id == "parent"),
                "the inline parent must be subscribed while the run is live: {live:?}"
            );
            release.notify_one();
        };
        let (result, ()) = tokio::join!(executor.run(), release_worker);
        result
    })
    .await
    .expect("the run must stop on the worker's budget error");

    let err = outcome.expect_err("the worker's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "only the worker calls");
    assert!(
        tracker.summary().total_cost_usd > 0.0,
        "the worker's call must be charged"
    );

    let instances = registry.read().await.find_all();
    assert!(
        instances.is_empty(),
        "the stopped run left instances registered: {instances:?}"
    );
    let subscriptions = bus.read().await.subscription_info();
    assert!(
        subscriptions.is_empty(),
        "the stopped run left subscriptions: {subscriptions:?}"
    );
}

// ── a background command is refused before its process starts (#650) ─────────

/// Guards: a background command under a stopped owner starts no process and
/// traces no `command_call`.
/// Fails without this change: `command_call` is traced and the process is
/// spawned before the owner is consulted.
#[tokio::test]
async fn refused_background_command_starts_no_process_and_traces_no_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("ran");
    let marker_for_forge = marker.display().to_string().replace('\\', "/");
    let src = format!(
        r#"fn main
  handle = command ["touch", "{}"] background true timeout 10s
  say handle
"#,
        marker_for_forge
    );
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    owner.seal();
    let manager = Arc::new(std::sync::Mutex::new(CommandManager::new()));
    let executor = TaskExecutor::new(parse_program(&src), pop_providers(), Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_command_manager(manager)
        .with_run_owner(owner);

    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("a refusal must end the run");
    let err = outcome.expect_err("a stopped run must refuse the background command");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "run stopped"),
        "unexpected error: {err:?}"
    );
    assert!(
        !marker.exists(),
        "a refused background command still started its process"
    );
    assert!(
        tracer
            .captured_log()
            .iter()
            .all(|(name, _)| name != "command_call"),
        "a refused background command must not trace command_call"
    );
}

// ── (l) a failed startup after worktree creation leaves no worktree ─────────

/// A real git repository entered as the process working directory:
/// `sandbox::create_worktree` runs `git worktree add` relative to the current
/// directory. The lock serialises tests that move the process cwd.
static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempRepo {
    path: PathBuf,
    old_cwd: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

impl TempRepo {
    fn new() -> Self {
        let lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cwd = std::env::current_dir().expect("current directory");
        let id = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("forge-639-worktree-{}-{}", std::process::id(), id));
        std::fs::create_dir_all(&raw).expect("create temp repo dir");
        let path = std::fs::canonicalize(&raw).expect("canonicalize temp repo dir");
        std::env::set_current_dir(&path).expect("enter temp repo dir");
        let repo = Self {
            path,
            old_cwd,
            _lock: lock,
        };
        run_git(&repo.path, &["init", "-q"]);
        run_git(
            &repo.path,
            &["config", "user.email", "forge-test@example.invalid"],
        );
        run_git(&repo.path, &["config", "user.name", "forge test"]);
        std::fs::write(repo.path.join("seed.txt"), "seed\n").expect("write seed file");
        run_git(&repo.path, &["add", "seed.txt"]);
        run_git(&repo.path, &["commit", "-q", "-m", "seed"]);
        repo
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.old_cwd);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

const FN_MAIN_ISOLATE_FAILS: &str = r#"agent child
  on start
    say "child-ran"

fn main
  spawn child as "c"
      isolate worktree "feature/639-failed-startup"
  say "main-finished"
"#;

/// Corrupt stored memory makes the child's startup fail inside the spawn
/// statement, after `create_worktree` succeeded. The child process owns the
/// worktree by then, so its drop has to remove it before `run()` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_startup_after_worktree_creation_leaves_no_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/639-failed-startup";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(
        !worktree.exists(),
        "the worktree must not exist before the run"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("store.redb");
    {
        let storage = ForgeStorage::open(&store_path).expect("open store");
        storage
            .store("agent:child:memory", "{ not memory json")
            .expect("seed corrupt memory");
    }
    let storage = Arc::new(ForgeStorage::open(&store_path).expect("reopen store"));

    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_ISOLATE_FAILS),
        pop_providers(),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry)
    .with_storage(storage);

    let outcome = tokio::time::timeout(Duration::from_secs(15), executor.run())
        .await
        .expect("the run must not hang on the child's startup error");
    let err = outcome.expect_err("a child whose startup fails must fail the spawn");
    assert!(
        matches!(err, RuntimeError::Storage { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        !worktree.exists(),
        "a startup failure after worktree creation left {} behind",
        worktree.display()
    );
}

/// `isolate worktree` runs first, then a later option fails. The worktree
/// exists when the spawn errors out and no child has been built yet, so the
/// spawn guard is what has to remove it.
const FN_MAIN_GUARDED_WORKTREE: &str = r#"agent child
  on start
    say "child-ran"

fn main
  spawn child as "c"
      isolate worktree "feature/639-guarded-worktree"
      with memory seed: 1 / 0
  say "main-finished"
"#;

/// A spawn that fails *between* creating the worktree and handing it to a child
/// process: the guard removes it, as a blocking task the owner tracks. The
/// startup-failure test above does not cover this — there the child owns the
/// worktree by the time it fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_option_that_fails_after_worktree_creation_leaves_no_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/639-guarded-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(
        !worktree.exists(),
        "the worktree must not exist before the run"
    );

    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_GUARDED_WORKTREE),
        pop_providers(),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), executor.run())
        .await
        .expect("the failing option must end the run");
    let err = outcome.expect_err("the failing option must fail the spawn");
    assert!(
        matches!(err, RuntimeError::DivisionByZero),
        "unexpected error: {err:?}"
    );
    assert!(
        !worktree.exists(),
        "a spawn that failed after worktree creation left {} behind",
        worktree.display()
    );
    assert_eq!(
        owner.running(),
        0,
        "the stop must have waited for the guard's removal"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "child-ran"),
        "the failed spawn ran its child: {lines:?}"
    );
}

/// Guards: normal completion of a `fn main` waits for the owner's cleanup task
/// that removes a detached agent's worktree, so `run()` returns with the
/// directory already gone and no cleanup task still running.
/// Fails without this change: the idle predicate becomes true while an owner
/// cleanup task is still running, so `run()` returns and `cleanup_running()` is
/// non-zero.
const FN_MAIN_NORMAL_WORKTREE: &str = r#"agent child
  on start
    say "child-done"

agent parent
  on start
    spawn child as "c"
      isolate worktree "feature/650-normal-cleanup"

fn main
  spawn parent as "p"
  say "main-finished"
"#;

#[tokio::test(start_paused = true)]
async fn normal_completion_waits_for_worktree_cleanup() {
    let repo = TempRepo::new();
    let branch = "feature/650-normal-cleanup";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(
        !worktree.exists(),
        "the worktree must not exist before the run"
    );
    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let (started_tx, mut started_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let cleanup = owner
        .spawn_cleanup({
            let release = release.clone();
            async move {
                started_tx.send(()).await.expect("signal cleanup start");
                release.notified().await;
            }
        })
        .expect("cleanup admitted");
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_NORMAL_WORKTREE),
        pop_providers(),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_run_owner(owner.clone());
    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });

    started_rx.recv().await.expect("cleanup started");
    wait_for_say(&tracer, "main-finished").await;
    wait_for_say(&tracer, "child-done").await;
    while worktree.exists() {
        tokio::task::yield_now().await;
    }
    loop {
        let idle = registry.write().await.detached_running(Some(&owner)) == 0;
        if idle {
            break;
        }
        tokio::task::yield_now().await;
    }

    // All other work is done; advance past the monitor's poll interval. Without
    // the cleanup check the run returns here while the cleanup task is held.
    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::task::yield_now().await;
    assert!(
        !run_task.is_finished(),
        "run() returned while owner cleanup was still running"
    );

    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("normal completion timed out")
        .expect("run task must not panic");
    assert!(result.is_ok(), "normal fn main run failed: {result:?}");
    cleanup.await.expect("cleanup task must finish");
    assert_eq!(
        owner.cleanup_running(),
        0,
        "run() must not return while owner cleanup is still running"
    );
    assert!(
        !worktree.exists(),
        "run() returned before removing {}",
        worktree.display()
    );
}

// ── foreground commands die with the run (#639) ──────────────────────────────

/// Kills a `sleep` a failing test would otherwise leave behind.
#[cfg(unix)]
struct SleepGuard(Arc<AtomicUsize>);

#[cfg(unix)]
impl Drop for SleepGuard {
    fn drop(&mut self) {
        let pid = self.0.load(Ordering::SeqCst);
        if pid != 0 && pid_alive(pid) {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        }
    }
}

/// True while the pid exists.
/// A killed child that its parent reaped is gone,
/// so `kill -0` failing is the ESRCH the test wants.
#[cfg(unix)]
fn pid_alive(pid: usize) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Blocks on the fifo the sleeper writes its pid into. One line is enough: the
/// test holds the fifo open itself, so end-of-file is not the release, and a
/// released reader reports `None` rather than panicking in a blocking task.
#[cfg(unix)]
fn read_pid(fifo: &Path) -> Option<usize> {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(std::fs::File::open(fifo).ok()?)
        .read_line(&mut line)
        .ok()?;
    line.trim().parse().ok()
}

/// `fn main` -> boss (inline) -> sleeper + failer (detached). The sleeper runs a
/// 600 s foreground `command` and writes its pid to the fifo first; the failer
/// crosses the budget on the test's release. The stop has to kill the running
/// command and reap it before `run()` returns.
#[cfg(unix)]
fn sleeper_command_program(fifo: &Path) -> String {
    format!(
        r#"use
  llm.reason

agent sleeper
  on start
    result = command ["sh", "-c", "echo $$ > {fifo}; exec sleep 600"] timeout 600s
    when result.sure -> say "sleeper-ran"
    else -> say "sleeper-failed"

agent failer
  on start
    result = reason "failer probe"
    say "failer-finished"

agent boss
  on start
    spawn sleeper as "s"
    spawn failer as "f"
    say "boss-finished"

fn main
  spawn boss as "b"
  say "main-finished"
"#,
        fifo = fifo.display()
    )
}

/// The same shape with `exec` (fixed 30 s timeout, so the stop is what ends the
/// sleep long before it could expire).
#[cfg(unix)]
fn sleeper_exec_program(fifo: &Path) -> String {
    format!(
        r#"use
  llm.reason

agent sleeper
  on start
    result = exec "echo $$ > {fifo}; exec sleep 600"
    when result.sure -> say "sleeper-ran"
    else -> say "sleeper-failed"

agent failer
  on start
    result = reason "failer probe"
    say "failer-finished"

agent boss
  on start
    spawn sleeper as "s"
    spawn failer as "f"
    say "boss-finished"

fn main
  spawn boss as "b"
  say "main-finished"
"#,
        fifo = fifo.display()
    )
}

/// Runs one of the two programs above: the fifo proves the command started, and
/// the pid must be gone when the budget error ends the run.
#[cfg(unix)]
async fn foreground_command_dies_with_the_run(build_program: fn(&Path) -> String, label: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let fifo = dir.path().join("sleeper.pid");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success(), "mkfifo failed");
    // Held open for reading and writing before the run starts: opening the fifo
    // can never block, and a reader parked on it can always be released below.
    let mut fifo_io = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open the fifo");
    let program = build_program(&fifo);

    let tracer = Tracer::with_capture();
    let (started_tx, _started_rx) = mpsc::unbounded_channel();
    let failer_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(LabelGatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            calls: Arc::new(AtomicUsize::new(0)),
            started: started_tx,
            worker_release: Arc::new(Notify::new()),
            failer_release: failer_release.clone(),
            leaf_release: Arc::new(Notify::new()),
        }),
    );
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(parse_program(&program), Arc::new(providers), Some(tracer))
        .with_stdout_echo(false)
        .with_cost_tracker(CostTracker::new(Some(0.001), 100))
        .with_instance_registry(registry)
        .with_event_bus(bus)
        .with_run_owner(owner.clone());

    let sleep_pid = Arc::new(AtomicUsize::new(0));
    let _sleep_guard = SleepGuard(sleep_pid.clone());
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            // The fifo write is the proof that the command is running: read it
            // on the blocking pool so the run keeps its worker threads. The pid
            // reaches the guard as soon as it is read, so a later failure still
            // kills the sleeper.
            let fifo_read = fifo.clone();
            let pid_slot = sleep_pid.clone();
            let pid = tokio::task::spawn_blocking(move || {
                let pid = read_pid(&fifo_read);
                if let Some(pid) = pid {
                    pid_slot.store(pid, Ordering::SeqCst);
                }
                pid
            })
            .await
            .expect("the fifo read must not be cancelled")
            .expect("the sleeper must write its pid");
            assert!(pid_alive(pid), "the {label} child must be running");
            // Now cross the budget: the run's stop has to take the command down.
            failer_release.notify_one();
            pid
        };
        let (result, pid) = tokio::join!(executor.run(), orchestrate);
        (result, pid)
    })
    .await
    .unwrap_or_else(|_| {
        // Release the parked reader before failing: the blocking task must not
        // be left waiting on a fifo nobody writes to.
        use std::io::Write;
        let _ = fifo_io.write_all(b"\n");
        panic!("the run must end once the budget is crossed")
    });

    let (result, pid) = outcome;
    let err = result.expect_err("the descendant's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        !pid_alive(pid),
        "the run stopped while its {label} child {pid} was still running"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "sleeper-ran"),
        "the killed command reported success: {lines:?}"
    );
}

/// A foreground `command` of a detached agent is killed when the run stops.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreground_command_dies_with_the_run() {
    foreground_command_dies_with_the_run(sleeper_command_program, "command").await;
}

/// The same for `exec`, whose timeout is fixed at 30 s.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreground_exec_dies_with_the_run() {
    foreground_command_dies_with_the_run(sleeper_exec_program, "exec").await;
}

// ── a live background command is ended and reaped before fn main returns ────

/// Answers the body's provider call only when the test releases it, so the
/// background command has time to write its pid before `fn main` finishes.
struct BodyGateProvider {
    name: String,
    caps: ProviderCapabilities,
    release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for BodyGateProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.release.notified().await;
        Ok(response(&self.name, "body-answer", 0.0))
    }
}

/// Guards: a background command still running when `fn main` completes is ended
/// with the run, and the run waits for its cleanup before returning `Ok`.
/// Fails without this change: the run waits for the command's 30 s timeout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fn_main_ends_a_live_background_command_and_waits_for_cleanup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fifo = dir.path().join("sleep.pid");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success(), "mkfifo failed");
    let _fifo_io = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open the fifo");
    let src = format!(
        r#"use
  llm.reason

fn main
  handle = command ["sh", "-c", "echo $$ > {fifo}; exec sleep 600"] background true timeout 30s
  result = reason "body gate"
  say result
"#,
        fifo = fifo.display()
    );
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BodyGateProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            release: release.clone(),
        }),
    );
    let manager = Arc::new(std::sync::Mutex::new(CommandManager::new()));
    let executor = TaskExecutor::new(
        parse_program(&src),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_command_manager(manager);

    let sleep_pid = Arc::new(AtomicUsize::new(0));
    let _sleep_guard = SleepGuard(sleep_pid.clone());
    let start = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let orchestrate = async {
            let fifo_read = fifo.clone();
            let pid_slot = sleep_pid.clone();
            let pid = tokio::task::spawn_blocking(move || {
                let pid = read_pid(&fifo_read);
                if let Some(pid) = pid {
                    pid_slot.store(pid, Ordering::SeqCst);
                }
                pid
            })
            .await
            .expect("fifo read task")
            .expect("the background command must write its pid");
            assert!(pid_alive(pid), "the background child must be running");
            release.notify_one();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("fn main must not wait for the background command timeout");
    let elapsed = start.elapsed();

    assert!(outcome.is_ok(), "unexpected error: {outcome:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "the run waited for the background command timeout: {elapsed:?}"
    );
    let pid = sleep_pid.load(Ordering::SeqCst);
    assert!(
        !pid_alive(pid),
        "the background child {pid} still exists after the run returned"
    );
}

// ── parallel flow stages run under the owner (#639) ──────────────────────────

/// Two stages in one wave: `held` parks in its provider call for good, `bad`
/// fails on the test's release. The flow's error has to take `held` down.
const FN_FLOW_HELD_STAGE: &str = r#"use
  llm.reason

flow heldflow
  gives Text

  stage held
    give reason "held probe"

  stage bad
    give reason "bad probe"

fn main
  say heldflow()
"#;

/// Parks the held stage's call until the end of the test and fails the other.
struct StageGatedProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    held_release: Arc<Notify>,
    bad_release: Arc<Notify>,
    held_completed: Arc<AtomicBool>,
}

#[async_trait]
impl LLMProvider for StageGatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("held") {
            let _ = self.started.send("held".to_string());
            self.held_release.notified().await;
            self.held_completed.store(true, Ordering::SeqCst);
            return Ok(response(&self.name, "held answer", 0.0));
        }
        let _ = self.started.send("bad".to_string());
        self.bad_release.notified().await;
        Err(ProviderError::Rejected {
            provider: self.name.clone(),
            reason: "bad stage failed".to_string(),
        })
    }
}

/// A stage that fails must not leave its parked sibling running: the flow
/// returns the error and the owner holds no stage afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_stage_takes_the_held_stage_down_with_it() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let held_release = Arc::new(Notify::new());
    let bad_release = Arc::new(Notify::new());
    let held_completed = Arc::new(AtomicBool::new(false));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(StageGatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            held_release: held_release.clone(),
            bad_release: bad_release.clone(),
            held_completed: held_completed.clone(),
        }),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_HELD_STAGE),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            // Both stages call the provider before either can fail: the wave
            // admits them together and the held one is released by nobody.
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach their provider");
                seen.insert(label);
            }
            // Both stages are the owner's tasks: they are spawned through it
            // before either can reach its provider call, and neither can finish
            // while it is held here.
            assert_eq!(
                owner.running(),
                2,
                "both stages must be tracked by the run owner"
            );
            bad_release.notify_one();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the failing stage must end the flow");

    let err = outcome.expect_err("the failing stage must fail the flow");
    assert!(
        matches!(err, RuntimeError::LLMError(ref msg) if msg.contains("bad stage failed")),
        "unexpected error: {err:?}"
    );
    assert!(
        !held_completed.load(Ordering::SeqCst),
        "the held stage's provider call was released"
    );
    assert_eq!(
        owner.running(),
        0,
        "the held stage is still running after the flow failed"
    );
}

/// Two stages in one wave that both give a value: the flow's result is decided
/// by the wave's declared order, not by which stage finishes first.
const FN_FLOW_WAVE_ORDER: &str = r#"use
  llm.reason

flow orderflow
  gives Text

  stage first
    give reason "first probe"

  stage second
    give reason "second probe"

fn main
  result = orderflow()
  say result
"#;

/// Parks the first-declared stage until the test releases it and answers the
/// second one straight away.
struct OrderGatedProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    first_release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for OrderGatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("first") {
            let _ = self.started.send("first".to_string());
            self.first_release.notified().await;
            return Ok(response(&self.name, "first answer", 0.0));
        }
        let _ = self.started.send("second".to_string());
        Ok(response(&self.name, "second answer", 0.0))
    }
}

/// Both stages give a value; the second-declared one finishes first. The flow
/// must still end on the second-declared value, which only declared-order
/// application produces (completion order would end on "first answer").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_applies_its_stages_in_declared_order() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let first_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(OrderGatedProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            first_release: first_release.clone(),
        }),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_WAVE_ORDER),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach their provider");
                seen.insert(label);
            }
            // `first` is parked in its provider call, so the owner's task count
            // can only fall to one when `second` has finished: release `first`
            // after the second-declared stage completed.
            while owner.running() != 1 {
                tokio::task::yield_now().await;
            }
            first_release.notify_one();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the wave must finish");

    outcome.expect("the flow must succeed");
    assert_eq!(
        executor.outputs(),
        vec!["second answer"],
        "the wave must apply its stages in declared order"
    );
}

/// Two stages in one wave that both fail, declared in the given order.
fn competing_error_program(first: &str, second: &str) -> String {
    format!(
        r#"use
  llm.reason

flow competing
  gives Text

  stage {first}
    give reason "{first} probe"

  stage {second}
    give reason "{second} probe"

fn main
  say competing()
"#
    )
}

/// Fails both stages from inside a *synchronous* wait: the wave's abort cannot
/// take a stage down between the wait and its error, so both failures reach the
/// wave and the declared order decides which one surfaces.
struct CompetingErrorProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<HashMap<String, std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for CompetingErrorProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("alpha") {
            "alpha"
        } else {
            "beta"
        };
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        release.recv().expect("the test releases both stages");
        Err(ProviderError::Rejected {
            provider: self.name.clone(),
            reason: format!("{label} failed"),
        })
    }
}

/// Both stages of the wave fail, and the second-declared one fails first: the
/// flow stays fail-fast, but the error it returns is the one of the first
/// declared failing stage, whatever the completion order was. Run in both
/// declaration orders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_stage_errors_keep_the_declared_order() {
    the_first_declared_failing_stage_wins("alpha", "beta").await;
    the_first_declared_failing_stage_wins("beta", "alpha").await;
}

async fn the_first_declared_failing_stage_wins(first: &str, second: &str) {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let mut releases = HashMap::new();
    let mut senders = HashMap::new();
    for label in ["alpha", "beta"] {
        let (tx, rx) = std::sync::mpsc::channel();
        senders.insert(label.to_string(), tx);
        releases.insert(label.to_string(), rx);
    }
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(CompetingErrorProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(&competing_error_program(first, second)),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            // Both stages are inside their provider call before either fails.
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach their provider");
                seen.insert(label);
            }
            assert_eq!(owner.running(), 2, "both stages must be the owner's tasks");
            // The second-declared stage fails first, so its error is the first
            // one the wave can read. The first-declared stage is inside a
            // synchronous wait, which the abort that follows cannot interrupt:
            // release it once the failing stage's task is gone, and its error
            // still reaches the wave.
            senders[second].send(()).expect("release the second stage");
            while owner.running() != 1 {
                tokio::task::yield_now().await;
            }
            senders[first].send(()).expect("release the first stage");
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the wave must end once both stages failed");

    let err = outcome.expect_err("both stages failed");
    assert!(
        matches!(err, RuntimeError::LLMError(ref msg) if msg.contains(&format!("{first} failed"))),
        "a {first}-then-{second} wave must return the first declared stage's error: {err:?}"
    );
}

/// Two stages in one wave: the first-declared stage fails with an ordinary
/// error after a short delay, the second-declared stage crosses the budget at
/// once.
const FN_FLOW_DECLARED_TERMINAL: &str = r#"use
  llm.reason

flow declaredfail
  gives Text

  stage first
    give reason "first probe"

  stage second
    give reason "second probe"

fn main
  say declaredfail()
"#;

struct DelayedFirstErrorProvider {
    name: String,
    caps: ProviderCapabilities,
    /// Set by the `first` branch from inside its synchronous wait, so the
    /// `second` branch returns only once the first stage's failing poll is
    /// already in flight and the wave's abort cannot cancel it.
    first_holding: Arc<Notify>,
    /// Set just before the `first` branch fails, so the test can show the
    /// wave joined the lower-declared stage before returning.
    first_ended: Arc<AtomicBool>,
}

#[async_trait]
impl LLMProvider for DelayedFirstErrorProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("first") {
            // A synchronous wait cannot be interrupted by the wave's abort, so
            // the lower-declared failure still reaches the wave after the
            // budget error is joined.
            let _ = tokio::task::block_in_place(|| {
                self.first_holding.notify_one();
                std::thread::sleep(Duration::from_millis(100));
            });
            self.first_ended.store(true, Ordering::SeqCst);
            Err(ProviderError::Rejected {
                provider: self.name.clone(),
                reason: "first failed".to_string(),
            })
        } else {
            // `second` crosses the budget at once; returning before `first`
            // holds its synchronous wait would let the wave's abort cancel that
            // stage before it has failed, which flips the declared-order result.
            self.first_holding.notified().await;
            Ok(response(&self.name, "second answer", 2.0))
        }
    }
}

/// Guards: a terminal stage error takes the eager path only when every lower
/// declared stage has already been joined; otherwise the drain decides, and
/// the terminal error wins over the lower-declared ordinary one.
/// Fails without this change: the second-declared stage's budget error is
/// joined first, then the first-declared ordinary error replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stage_error_waits_for_lower_declared_stages() {
    let first_ended = Arc::new(AtomicBool::new(false));
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(DelayedFirstErrorProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            first_holding: Arc::new(Notify::new()),
            first_ended: Arc::clone(&first_ended),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_DECLARED_TERMINAL),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(RunOwner::new())
    .with_cost_tracker(CostTracker::new(Some(0.001), 100));

    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the wave must end");
    let err = outcome.expect_err("both stages failed");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "the terminal budget error must win over the first-declared ordinary error: {err:?}"
    );
    assert!(
        first_ended.load(Ordering::SeqCst),
        "the wave returned before the lower-declared stage had ended"
    );
}

/// First-declared stage fails ordinarily once the second-declared stage
/// is inside its synchronous wait, so the wave's abort cannot cancel
/// that wait before it crosses the budget. The terminal error must win
/// over the earlier ordinary one, whichever joined first.
struct OrdinaryThenBudgetProvider {
    name: String,
    caps: ProviderCapabilities,
    /// Set by the `second` branch from inside its synchronous wait, so
    /// the `first` branch fails only once that wait is already in flight.
    second_holding: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for OrdinaryThenBudgetProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("first") {
            self.second_holding.notified().await;
            Err(ProviderError::Rejected {
                provider: self.name.clone(),
                reason: "first failed".to_string(),
            })
        } else {
            let holding = Arc::clone(&self.second_holding);
            let _ = tokio::task::block_in_place(|| {
                holding.notify_one();
                std::thread::sleep(Duration::from_millis(100));
            });
            Ok(response(&self.name, "second answer", 2.0))
        }
    }
}

/// Guards: a terminal stage error wins over an ordinary error of an earlier
/// stage. Fails without this change: the first-declared ordinary error wins
/// by declaration order alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stage_error_wins_over_an_earlier_ordinary_error() {
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(OrdinaryThenBudgetProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            second_holding: Arc::new(Notify::new()),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_DECLARED_TERMINAL),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(RunOwner::new())
    .with_cost_tracker(CostTracker::new(Some(0.001), 100));

    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the wave must end");
    let err = outcome.expect_err("both stages failed");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "the terminal budget error must win over the earlier ordinary error: {err:?}"
    );
}

/// Two stages in one wave: `budget` crosses the budget while `held` is inside a
/// synchronous call that an abort cannot interrupt.
const FN_FLOW_BUDGET_STAGE: &str = r#"use
  llm.reason

flow budgetflow
  gives Text

  stage budget
    give reason "budget probe"

  stage held
    give reason "held probe"

fn main
  say budgetflow()
"#;

/// Returns a budget-crossing response for `budget` and parks `held` in a
/// synchronous receive for good.
struct BudgetAndSyncHoldProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<HashMap<String, std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for BudgetAndSyncHoldProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("budget") {
            "budget"
        } else {
            "held"
        };
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        let _ = release.recv();
        let cost = if label == "budget" { 2.0 } else { 0.0 };
        Ok(response(&self.name, "stage answer", cost))
    }
}

/// Guards: a terminal stage error ends the flow without a second stop deadline;
/// the run's own stop is the single bounded wait.
/// Fails without this change: the wave first waits one full stop limit to drain
/// the synchronously held sibling, then the run's stop waits another, taking
/// more than 4.5s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stage_error_does_not_add_a_second_deadline() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (budget_tx, budget_rx) = std::sync::mpsc::channel();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let mut releases = HashMap::new();
    releases.insert("budget".to_string(), budget_rx);
    releases.insert("held".to_string(), held_rx);
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BudgetAndSyncHoldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    let tracker = CostTracker::new(Some(0.001), 100);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_BUDGET_STAGE),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone())
    .with_cost_tracker(tracker);

    let start = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach the provider");
                seen.insert(label);
            }
            budget_tx.send(()).expect("release the budget stage");
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the terminal stage error must end the run");
    let elapsed = start.elapsed();

    let err = outcome.expect_err("the budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed < Duration::from_millis(4500),
        "the terminal stage error took two stop deadlines: {:?}",
        elapsed
    );
    assert_eq!(
        owner.running(),
        1,
        "the synchronously held stage must be reported as one outstanding task"
    );

    held_tx.send(()).expect("release the held stage");
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stopped wave's tasks must end once the held stage is released");
}

/// Both stages park in their provider call until the owner is sealed.
const FN_FLOW_STOPPED_WAVE: &str = r#"use
  llm.reason

flow stopwave
  gives Text

  stage first
    give reason "first probe"

  stage second
    give reason "second probe"

fn main
  say stopwave()
"#;

struct BothHeldProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for BothHeldProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let _ = self.started.send(req.prompt);
        self.release.notified().await;
        Ok(response(&self.name, "should not complete", 0.0))
    }
}

/// Guards: a wave whose stages were all cancelled by the stop is a refusal, not
/// an empty success.
/// Fails without this change: no failure is recorded and the flow returns `Ok`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_cancelled_by_a_stop_returns_the_refusal() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BothHeldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            release,
        }),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_STOPPED_WAVE),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach the provider");
                seen.insert(label);
            }
            owner.seal();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the stopped wave must end the run");

    let err = outcome.expect_err("a stopped wave must be refused, not succeed");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg == "flow refused: the run is stopping"),
        "unexpected error: {err:?}"
    );
    assert!(
        executor.outputs().is_empty(),
        "the refused wave published a result: {:?}",
        executor.outputs()
    );
}

/// Both stages of the wave return `Ok`; the second stage seals the shared
/// owner after the first stage has finished and before the wave's final check.
const FN_FLOW_ALL_OK_STOPPED: &str = r#"use
  llm.reason

flow allok
  gives Text

  stage first
    give reason "first probe"

  stage second
    give reason "second probe"

fn main
  say allok()
"#;

struct SealAfterPeerProvider {
    name: String,
    caps: ProviderCapabilities,
    owner: RunOwner,
}

#[async_trait]
impl LLMProvider for SealAfterPeerProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("first") {
            Ok(response(&self.name, "first answer", 0.0))
        } else {
            while self.owner.running() != 1 {
                tokio::task::yield_now().await;
            }
            self.owner.seal();
            Ok(response(&self.name, "second answer", 0.0))
        }
    }
}

/// Guards: the stop refusal applies only to a wave that lost stages, not to one
/// whose stages all joined `Ok` before another executor sealed the owner.
/// Fails without this change: the wave returns `flow refused: the run is stopping`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_with_all_stages_ok_returns_ok_after_the_owner_is_sealed() {
    let owner = RunOwner::new();
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(SealAfterPeerProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            owner: owner.clone(),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_ALL_OK_STOPPED),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner);

    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the wave must finish");
    assert!(
        outcome.is_ok(),
        "a wave whose stages all returned Ok must succeed: {outcome:?}"
    );
}

/// A one-stage wave checks the owner too: after the stop, the flow refuses and
/// the stage's provider is never called.
const FN_FLOW_ONE_STAGE: &str = r#"use
  llm.reason

flow onestage
  gives Text

  stage only
    give reason "only probe"

fn main
  say onestage()
"#;

/// The run is already stopping when it starts, and only the wave's own check can
/// refuse it: a one-stage wave used to skip it and run the stage anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_stage_wave_refuses_once_the_run_is_stopping() {
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    owner.seal();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_ONE_STAGE),
        pop_providers(),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("a refusal must end the run");
    let err = outcome.expect_err("the wave must refuse after the stop");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg == "flow refused: the run is stopping"),
        "unexpected error: {err:?}"
    );
    // The stage's only statement is the provider call: had it run, the flow
    // would have succeeded and said its answer.
    assert!(
        executor.outputs().is_empty(),
        "the refused stage ran: {:?}",
        executor.outputs()
    );
}

// ── the wave never seals the run (#655) ─────────────────────────────────────

/// `fn main` spawns `parent` inline; `parent` spawns `host` detached, and
/// `host`'s `on start` runs a two-stage flow. The host is the task that carries
/// the flow's error, and it is an owner task, so a seal would abort it.
const FN_MAIN_FLOW_AGENT: &str = r#"use
  llm.reason

flow hostflow
  gives Text

  stage budget
    give reason "budget probe"

  stage held
    give reason "held probe"

agent host
  on start
    say hostflow()

agent parent
  on start
    spawn host as "h"
    say "parent-finished"

fn main
  spawn parent as "p"
  say "main-finished"
"#;

/// Answers the `budget` stage after the test's release with a cost that crosses
/// the run's budget, and parks `held` until its task is aborted. The drop of
/// the parked future is reported, so the test knows the wave's abort is in
/// flight without waiting a deadline for it.
struct BudgetStageAndDropProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    budget_release: Arc<Notify>,
    aborted: mpsc::UnboundedSender<()>,
}

struct AbortSignal(mpsc::UnboundedSender<()>);

impl Drop for AbortSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[async_trait]
impl LLMProvider for BudgetStageAndDropProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let budget = req.prompt.contains("budget");
        let _ = self
            .started
            .send(if budget { "budget" } else { "held" }.to_string());
        if budget {
            self.budget_release.notified().await;
            return Ok(response(&self.name, "budget answer", 2.0));
        }
        let _abort_signal = AbortSignal(self.aborted.clone());
        std::future::pending::<Result<CompletionResponse, ProviderError>>().await
    }
}

/// Guards: a terminal stage error keeps the typed error of the agent that hosts
/// the flow. The run returns `BudgetExceeded`.
/// Fails without this change (#655): the wave seals the run owner, the seal
/// aborts the host task while `shutdown` waits for the bus write guard the test
/// holds, the typed error is dropped with the task, and the cancelled join
/// reads as the stop: the run returns `Ok`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stage_error_in_an_agent_keeps_the_run_error() {
    let tracer = Tracer::with_capture();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (aborted_tx, mut aborted_rx) = mpsc::unbounded_channel();
    let budget_release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BudgetStageAndDropProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            budget_release: budget_release.clone(),
            aborted: aborted_tx,
        }),
    );
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_FLOW_AGENT),
        Arc::new(providers),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone())
    .with_event_bus(bus.clone())
    .with_cost_tracker(CostTracker::new(Some(0.001), 100));

    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach the provider");
                seen.insert(label);
            }
            // Hold the bus the host's `shutdown` waits for, fail the stage, and
            // release only once the wave aborted its parked sibling: on a wave
            // that seals, the seal lands on that wait.
            let bus_guard = bus.write().await;
            budget_release.notify_one();
            aborted_rx
                .recv()
                .await
                .expect("the wave must abort the held stage");
            drop(bus_guard);
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the run must return");

    let err = outcome.expect_err("the stage's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
}

/// Three stages in one wave: `gate` parks in its provider, `budget` crosses the
/// budget on the test's release, `held` parks in a synchronous call an abort
/// cannot interrupt. Only the `budget` stage fails.
const FN_FLOW_THREE_STAGE: &str = r#"use
  llm.reason

flow threestage
  gives Text

  stage gate
    give reason "gate probe"

  stage budget
    give reason "budget probe"

  stage held
    give reason "held probe"

fn main
  say threestage()
"#;

/// Two stages in one wave: `gate` parks in its provider, `held` in a
/// synchronous call.
const FN_FLOW_TWO_STAGE: &str = r#"use
  llm.reason

flow twostage
  gives Text

  stage gate
    give reason "gate probe"

  stage held
    give reason "held probe"

fn main
  say twostage()
"#;

/// Parks `gate` on a `Notify`, answers `budget` with a budget-crossing cost
/// after the test's release, and parks `held` in a synchronous receive for
/// good: an abort cannot end it.
struct GatedSyncHoldProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    gate_release: Arc<Notify>,
    budget_release: Arc<Notify>,
    held_release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl LLMProvider for GatedSyncHoldProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("gate") {
            "gate"
        } else if req.prompt.contains("budget") {
            "budget"
        } else {
            "held"
        };
        let _ = self.started.send(label.to_string());
        if label == "held" {
            let _ = self
                .held_release
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv();
            return Ok(response(&self.name, "held answer", 0.0));
        }
        if label == "gate" {
            self.gate_release.notified().await;
        } else {
            self.budget_release.notified().await;
        }
        let cost = if label == "budget" { 2.0 } else { 0.0 };
        Ok(response(&self.name, "stage answer", cost))
    }
}

fn gated_sync_hold_executor(
    src: &str,
    provider: GatedSyncHoldProvider,
    owner: &RunOwner,
) -> TaskExecutor {
    let mut providers = ProviderRegistry::new("mock");
    providers.register("mock", Arc::new(provider));
    TaskExecutor::new(
        parse_program(src),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone())
    .with_cost_tracker(CostTracker::new(Some(0.001), 100))
}

/// Guards: the eager terminal path is taken as soon as every lower-declared
/// stage is joined, whichever join completes it. A sibling cancelled by the
/// wave's abort is such a join.
/// Fails without this change (#655): the cancelled sibling does not re-check
/// the eager condition, so the wave waits its full drain deadline for the
/// synchronously held stage and the run's stop waits another: over 6 s instead
/// of the one bounded stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stage_error_returns_once_the_cancelled_sibling_joined() {
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let gate_release = Arc::new(Notify::new());
    let budget_release = Arc::new(Notify::new());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let owner = RunOwner::new();
    let executor = gated_sync_hold_executor(
        FN_FLOW_THREE_STAGE,
        GatedSyncHoldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            gate_release: gate_release.clone(),
            budget_release: budget_release.clone(),
            held_release: std::sync::Mutex::new(held_rx),
        },
        &owner,
    );

    let (outcome, released_at) = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 3 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("all three stages must reach the provider");
                seen.insert(label);
            }
            // The measurement starts at the failure, not at the wave's start:
            // a second stop deadline is the difference under test.
            let released_at = std::time::Instant::now();
            budget_release.notify_one();
            released_at
        };
        let (result, released_at) = tokio::join!(executor.run(), orchestrate);
        (result, released_at)
    })
    .await
    .expect("the terminal stage error must end the run");
    let elapsed = released_at.elapsed();

    let err = outcome.expect_err("the budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    // The fix returns after the one stop deadline (~3 s); the two-deadline path
    // this guards against is ~6 s (the wave's drain, then the run's stop), so
    // 5 s separates them with a second of margin over the single stop (#655).
    assert!(
        elapsed < Duration::from_secs(5),
        "the wave added its own drain deadline before the run's stop: {elapsed:?}"
    );

    // The synchronously held stage is the one the run's stop reports and the
    // only way to end it; releasing it lets the runtime finish the test.
    held_tx.send(()).expect("release the held stage");
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the released stage must let every task the run left behind end");
}

/// Guards: a stage cancelled by a stop while the owner is stopped starts the
/// wave's bounded drain deadline, so a sibling inside a synchronous call cannot
/// hold the flow forever.
/// Fails without this change (#655): the wave waits for the synchronously held
/// stage with no deadline and `run()` never returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_with_a_held_stage_returns_after_an_external_stop() {
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let gate_release = Arc::new(Notify::new());
    let budget_release = Arc::new(Notify::new());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let owner = RunOwner::new();
    let executor = gated_sync_hold_executor(
        FN_FLOW_TWO_STAGE,
        GatedSyncHoldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            gate_release: gate_release.clone(),
            budget_release: budget_release.clone(),
            held_release: std::sync::Mutex::new(held_rx),
        },
        &owner,
    );

    let outcome = tokio::time::timeout(Duration::from_secs(8), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach the provider");
                seen.insert(label);
            }
            // The stop cancels the parked stage; the stage inside the
            // synchronous call stays.
            owner.seal();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the stopped wave must return instead of waiting for the held stage");

    let err = outcome.expect_err("a wave that lost a stage to the stop must be refused");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg == "flow refused: the run is stopping"),
        "unexpected error: {err:?}"
    );

    held_tx.send(()).expect("release the held stage");
    while owner.running() != 0 {
        tokio::task::yield_now().await;
    }
}

/// Both stages park inside a synchronous receive, so neither join can
/// complete and an abort cannot end either stage.
struct BothHeldSynchronouslyProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<HashMap<String, std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for BothHeldSynchronouslyProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("gate") {
            "gate"
        } else {
            "held"
        };
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        let _ = tokio::task::block_in_place(move || release.recv());
        Ok(response(&self.name, "stage answer", 0.0))
    }
}

/// Guards: a stop that arrives while both stages are inside synchronous
/// calls arms the wave's drain deadline from the join wait itself, so the
/// wave ends bounded instead of waiting for either stage forever.
/// Fails without this change: the join has no stop branch and no deadline,
/// and `run()` never returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_with_both_stages_held_synchronously_is_bounded_by_an_external_stop() {
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let mut releases = HashMap::new();
    releases.insert("gate".to_string(), gate_rx);
    releases.insert("held".to_string(), held_rx);
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(BothHeldSynchronouslyProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_TWO_STAGE),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let start = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(12), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 2 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("both stages must reach the provider");
                seen.insert(label);
            }
            // Both stages are inside their synchronous waits now; the seal
            // arms the drain deadline while the wave is still in its join.
            owner.seal();
        };
        let (result, ()) = tokio::join!(executor.run(), orchestrate);
        result
    })
    .await
    .expect("the stopped wave must return instead of waiting for held stages");
    let elapsed = start.elapsed();

    let err = outcome.expect_err("a wave that lost both stages to the stop must be refused");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg == "flow refused: the run is stopping"),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(3) - Duration::from_millis(100),
        "the wave returned before its drain deadline: {elapsed:?}"
    );

    gate_tx.send(()).expect("release the gate stage");
    held_tx.send(()).expect("release the held stage");
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the released stages must let every task the run left behind end");
}

/// Seals the owner once the held stage is inside its synchronous call, then
/// returns `Ok` for the gate stage: the gate joins `Ok` under a stopped owner
/// while the held sibling cannot end.
struct SealThenOkProvider {
    name: String,
    caps: ProviderCapabilities,
    held_flag: Arc<AtomicBool>,
    held_release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    owner: RunOwner,
}

#[async_trait]
impl LLMProvider for SealThenOkProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if req.prompt.contains("held") {
            self.held_flag.store(true, Ordering::SeqCst);
            let release = self
                .held_release
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("one release for the held stage");
            // The synchronous wait must not block a worker thread.
            let _ = tokio::task::block_in_place(move || {
                let _ = release.recv();
            });
            return Ok(response(&self.name, "held answer", 0.0));
        }
        while !self.held_flag.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        self.owner.seal();
        Ok(response(&self.name, "gate answer", 0.0))
    }
}

/// Guards: the wave's drain deadline is armed when a stage joins `Ok` under a
/// stopped owner, not only when a join is cancelled. Fails without this
/// change: the held sibling holds the wave with no bound and `run()` hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wave_whose_stage_joins_ok_under_a_stopped_owner_is_bounded() {
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let owner = RunOwner::new();
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(SealThenOkProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            held_flag: Arc::new(AtomicBool::new(false)),
            held_release: std::sync::Mutex::new(Some(held_rx)),
            owner: owner.clone(),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_TWO_STAGE),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(12), executor.run())
        .await
        .expect("the wave must end once the owner is stopped, Ok join included");
    let err = outcome.expect_err("a wave that lost a stage to the stop must be refused");
    assert!(
        matches!(err, RuntimeError::FlowError(ref msg) if msg == "flow refused: the run is stopping"),
        "unexpected error: {err:?}"
    );

    held_tx.send(()).expect("release the held stage");
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the released stage must let every task the run left behind end");
}

/// Guards: a flow wave without a run owner waits, bounded, for the stages it
/// aborts on a terminal stage error before returning, instead of dropping the
/// join set and returning at once. Fails without this change: `run()` returns
/// with the synchronously held stage still running. The flow is called through
/// an endpoint, the owner-less entry point (`forge serve`, `forge send`):
/// `run()` always installs an owner, whose stop would mask the wave.
const FN_FLOW_THREE_STAGE_ENDPOINT: &str = r#"use
  llm.reason

flow threestage
  gives Text

  stage gate
    give reason "gate probe"

  stage budget
    give reason "budget probe"

  stage held
    give reason "held probe"

endpoint run_flow() -> Text
  give threestage()
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_stage_error_without_an_owner_waits_bounded_for_aborted_stages() {
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let gate_release = Arc::new(Notify::new());
    let budget_release = Arc::new(Notify::new());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(GatedSyncHoldProvider {
            name: "mock".to_string(),
            caps: priced_caps(),
            started: started_tx,
            gate_release,
            budget_release: budget_release.clone(),
            held_release: std::sync::Mutex::new(held_rx),
        }),
    );
    let executor = TaskExecutor::new(
        parse_program(FN_FLOW_THREE_STAGE_ENDPOINT),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_cost_tracker(CostTracker::new(Some(0.001), 100));

    let (outcome, released_at) = tokio::time::timeout(Duration::from_secs(15), async {
        let orchestrate = async {
            let mut seen = HashSet::new();
            while seen.len() < 3 {
                let label = started_rx
                    .recv()
                    .await
                    .expect("all three stages must reach the provider");
                seen.insert(label);
            }
            let released_at = std::time::Instant::now();
            budget_release.notify_one();
            released_at
        };
        let (result, released_at) = tokio::join!(
            executor.exec_endpoint("run_flow", HashMap::new(), None),
            orchestrate
        );
        (result, released_at)
    })
    .await
    .expect("the terminal stage error must end the run");
    let elapsed = released_at.elapsed();

    let err = outcome.expect_err("the budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(3) - Duration::from_millis(100),
        "the wave returned before waiting for the aborted stage: {elapsed:?}"
    );
    held_tx.send(()).expect("release the held stage");
}

/// Guards: normal completion of a `fn main` bounds its wait for the owner's
/// cleanup tasks. With every other part of the run idle the run returns after
/// one deadline, whether or not a cleanup task ended, and reports the count.
/// Fails without this change (#655): `run()` waits for the cleanup task with no
/// bound and never returns.
const FN_MAIN_NORMAL_CLEANUP: &str = r#"fn main
  say "main-finished"
"#;

#[tokio::test(start_paused = true)]
async fn normal_completion_bounds_the_cleanup_wait() {
    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    // The only work left once the body is done, and it never ends.
    let held = owner
        .spawn_cleanup(std::future::pending::<()>())
        .expect("cleanup admitted");
    let executor = TaskExecutor::new(
        parse_program(FN_MAIN_NORMAL_CLEANUP),
        pop_providers(),
        Some(tracer.clone()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_run_owner(owner.clone());
    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });

    wait_for_say(&tracer, "main-finished").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if registry.write().await.detached_running(Some(&owner)) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the body's detached work must be idle before the cleanup wait is measured");

    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(10), run_task)
        .await
        .expect("the bounded cleanup wait must end the run")
        .expect("run task must not panic");
    let elapsed = started.elapsed();
    assert!(result.is_ok(), "normal fn main run failed: {result:?}");
    // The paused clock only advances in poll steps, so the runtime can set its
    // deadline just before `started` is taken: 10 ms of slack for a 1 ms step,
    // far below the deadline a run that skipped the wait would show (#655).
    assert!(
        elapsed >= Duration::from_secs(3) - Duration::from_millis(10),
        "the run gave up on the cleanup task before its deadline: {elapsed:?}"
    );
    assert_eq!(
        owner.cleanup_running(),
        1,
        "the held cleanup task is what the run stopped waiting for"
    );
    drop(held);
}
