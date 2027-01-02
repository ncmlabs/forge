// #651: two runs sharing one instance registry must not consume each
// other's detached results. B's detached child crosses its budget while
// A's child is still parked; A must still end normally and B must get the
// budget error. Ordering comes from provider gates, not fixed waits.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    AnswerConfidence, CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities,
    ProviderError,
};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

const TWO_RUNS: &str = r#"use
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

/// A provider that parks each call until the test releases it, then answers
/// at the configured price.
struct GatedProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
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
        let _ = self.started.send(self.name.clone());
        self.release.notified().await;
        Ok(CompletionResponse {
            content: "gated answer".to_string(),
            tool_calls: vec![],
            tokens_in: 10,
            tokens_out: 5,
            latency_ms: 1,
            model_used: "mock-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd: (10.0 / 1000.0) * self.caps.cost_per_1k_input_tokens
                + (5.0 / 1000.0) * self.caps.cost_per_1k_output_tokens,
            confidence: AnswerConfidence::measured(0.85),
        })
    }
}

fn gated_executor(
    registry: &SharedInstanceRegistry,
    owner: &RunOwner,
    price: f32,
    budget: Option<f32>,
) -> (TaskExecutor, Arc<Notify>, mpsc::UnboundedReceiver<String>) {
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new("mock");
    providers.register(
        "mock",
        Arc::new(GatedProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities {
                cost_per_1k_input_tokens: price,
                cost_per_1k_output_tokens: price,
                ..Default::default()
            },
            started: started_tx,
            release: release.clone(),
        }),
    );
    let mut executor = TaskExecutor::new(
        forge::parser::parse(TWO_RUNS).expect("test source must parse"),
        Arc::new(providers),
        Some(Tracer::with_capture()),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_run_owner(owner.clone());
    if let Some(budget) = budget {
        executor = executor.with_cost_tracker(CostTracker::new(Some(budget), 100));
    }
    (executor, release, started_rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_runs_on_one_registry_get_only_their_own_detached_error() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner_a = RunOwner::new();
    let owner_b = RunOwner::new();
    let (executor_a, release_a, mut started_a) = gated_executor(&registry, &owner_a, 0.0, None);
    let (executor_b, release_b, mut started_b) =
        gated_executor(&registry, &owner_b, 1.0, Some(0.001));

    let run_a = tokio::spawn(async move { executor_a.run().await });
    let run_b = tokio::spawn(async move { executor_b.run().await });

    // Both detached workers are parked in their providers before either is
    // released, so both runs are draining the shared registry.
    let (a_started, b_started) = tokio::time::timeout(Duration::from_secs(5), async {
        let a = started_a.recv().await.expect("A's worker must call");
        let b = started_b.recv().await.expect("B's worker must call");
        (a, b)
    })
    .await
    .expect("both workers must reach their provider");
    assert_eq!(a_started, "mock");
    assert_eq!(b_started, "mock");

    // B's child crosses its budget first, while A is still waiting on its
    // own child. A must not take B's error.
    release_b.notify_one();
    let result_b = tokio::time::timeout(Duration::from_secs(5), run_b)
        .await
        .expect("B must not hang")
        .expect("B join");
    let err = result_b.expect_err("B's detached budget error must fail B");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error for B: {err:?}"
    );
    assert!(!run_a.is_finished(), "A must still be waiting on its child");

    release_a.notify_one();
    let result_a = tokio::time::timeout(Duration::from_secs(5), run_a)
        .await
        .expect("A must not hang")
        .expect("A join");
    result_a.expect("A must end normally, not with B's budget error");
}

/// A normal end removes the owner's entry but does not close the owner: a
/// second run with it still waits for its own detached child.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_run_with_the_same_owner_gets_its_detached_error() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    // One call costs 0.015: the first run stays within the budget.
    let (executor, release, _started) =
        gated_executor(&registry, &RunOwner::new(), 1.0, Some(0.02));

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the first run must not hang")
        .expect("the first run stays within the budget");

    release.notify_one();
    let err = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the second run must not hang")
        .expect_err("the second run must read its child's budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
}

/// Every stop goes through `RunOwner::stop`, also one from a signal.
#[tokio::test]
async fn stopping_an_owner_drops_only_its_own_detached_entry() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (stopped, other) = (RunOwner::new(), RunOwner::new());
    for owner in [&stopped, &other] {
        let child = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        registry.write().await.track_detached(Some(owner), child);
    }

    stopped.stop(&registry, None, Duration::from_secs(5)).await;

    let mut registry = registry.write().await;
    assert_eq!(registry.detached_running(Some(&stopped)), 0);
    assert_eq!(registry.detached_running(Some(&other)), 1);
}
