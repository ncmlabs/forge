// Acceptance tests for run ownership (#656): plan acceptance items 3, 6 and 8.
// Tests only. Synchronization uses channels, Notify, FIFOs and paused time.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use forge::ast::{AgentDecl, Program, ScheduleMode, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::task_owner::RunOwner;
use forge::runtime::warded::AgentBlueprint;
use forge::tracer::Tracer;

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
