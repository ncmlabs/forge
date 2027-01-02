// Regression tests for #615 (first part): concurrent wake admission, correlation
// routing and scheduled wake storage errors.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use forge::ast::{AgentDecl, Program, ScheduleMode, TopLevel};
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::{AgentProcess, LiveStateClaim};
use forge::runtime::agent_lifecycle::{AgentLifecycle, AgentLifecycleError};
use forge::runtime::clock::{MockClock, SharedClock};
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::{EventBus, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::{ForgeStorage, ScheduleStatus, SharedStorage};
use forge::runtime::task_owner::RunOwner;
use forge::runtime::wake_service::{
    BudgetQuery, FireOutcome, ScheduleRegistration, WakeService, WakeServiceConfig,
};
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
    Arc::new(ProviderRegistry::new("test"))
}

fn blueprint_from(program: &Program, agent: &str, tracer: Option<Tracer>) -> AgentBlueprint {
    AgentBlueprint {
        decl: agent_decl(program, agent),
        states: None,
        program: program.clone(),
        registry: mock_providers(),
        tracer,
        skill_executor: None,
        source: None,
    }
}

fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = ForgeStorage::open(&dir.path().join("wake-errors.redb")).expect("open storage");
    (dir, Arc::new(storage))
}

fn seed_valid_note_memory(storage: &SharedStorage, agent: &str, text: &str) {
    let blob = serde_json::json!({
        "note": {
            "value": { "Text": text },
            "confidence": 1.0,
            "source": "Deterministic",
        }
    });
    storage
        .store(&format!("agent:{agent}:memory"), &blob.to_string())
        .expect("seed stored memory");
}

fn noop_budget() -> BudgetQuery {
    Arc::new(|_| None)
}

fn fast_config() -> WakeServiceConfig {
    WakeServiceConfig {
        instance_id: "test-instance".into(),
        tick_interval: StdDuration::from_millis(50),
        claim_ttl: StdDuration::from_secs(60),
        catchup_stagger: StdDuration::from_millis(1),
        max_consecutive_errors: 3,
    }
}

const WAKE_STATE_SRC: &str = r#"event Hold
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Hold
  on Hold(n: Number)
    say "hold"
"#;

fn wake_lifecycle(
    program: &Program,
    storage: SharedStorage,
    bus: SharedEventBus,
    registry: SharedInstanceRegistry,
    owner: Option<RunOwner>,
) -> Arc<AgentLifecycle> {
    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(program, "worker", None),
    )]));
    let lifecycle = AgentLifecycle::new(blueprints, registry, bus, Some(storage), None);
    let lifecycle = match owner {
        Some(owner) => lifecycle.with_run_owner(owner),
        None => lifecycle,
    };
    Arc::new(lifecycle)
}

async fn concurrent_wake_keeps_one_instance(with_owner: bool) {
    let program = parse_program(WAKE_STATE_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "kept");
    let bus = EventBus::new_shared(None);
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = with_owner.then(RunOwner::new);
    let lifecycle = wake_lifecycle(
        &program,
        storage,
        bus.clone(),
        registry.clone(),
        owner.clone(),
    );

    // Hold the bus write guard so both wakes pass the fast live check and
    // suspend before either can subscribe or register.
    let bus_guard = bus.write().await;
    let first = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("worker").await }
    });
    tokio::task::yield_now().await;
    let second = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("worker").await }
    });
    tokio::task::yield_now().await;
    drop(bus_guard);

    let (first, second) = tokio::time::timeout(StdDuration::from_secs(2), async {
        let (first, second) = tokio::join!(first, second);
        (
            first.expect("first join").expect("first wake"),
            second.expect("second join").expect("second wake"),
        )
    })
    .await
    .expect("both concurrent wakes must finish");

    assert_eq!(first.agent_name, "worker");
    assert_eq!(second.agent_name, "worker");
    assert_eq!(
        first.instance_id, second.instance_id,
        "both callers must get the same live instance id"
    );
    let already_live = [first.was_already_live, second.was_already_live]
        .into_iter()
        .filter(|live| *live)
        .count();
    assert_eq!(
        already_live, 1,
        "exactly one wake must reuse the live instance"
    );

    {
        let reg = registry.read().await;
        assert_eq!(reg.len(), 1, "exactly one instance must stay registered");
        let live = reg.find_by_name("worker");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].instance_id, first.instance_id);
    }
    assert_eq!(
        bus.read().await.subscriber_count("Hold"),
        1,
        "a losing wake must leave no subscription behind"
    );
    if let Some(owner) = owner {
        assert!(owner.owned_instances().contains(&first.instance_id));
    }

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_wake_without_owner_keeps_one_instance() {
    concurrent_wake_keeps_one_instance(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_wake_with_owner_keeps_one_instance() {
    concurrent_wake_keeps_one_instance(true).await;
}

const LOST_UPDATE_SRC: &str = r#"event Hold
  n: Number

agent worker
  memory persistent
    note: Text
  on start
    say "note={memory.note}"
    retire

agent blocker
  subscribe Hold
  on Hold(n: Number)
    say "hold"
"#;

const LOST_UPDATE_WRITER_SRC: &str = r#"agent worker
  memory persistent
    note: Text
  on start
    memory.note = "new"
    retire
"#;

#[tokio::test(flavor = "current_thread")]
async fn wake_restores_state_written_while_another_instance_registers_and_ends() {
    let program = parse_program(LOST_UPDATE_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "old");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let blueprints = Arc::new(HashMap::from([
        (
            "worker".to_string(),
            blueprint_from(&program, "worker", Some(tracer.clone())),
        ),
        (
            "blocker".to_string(),
            blueprint_from(&program, "blocker", None),
        ),
    ]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));

    // Hold the bus write guard so the blocker wake takes the lifecycle's
    // admission mutex and suspends before registration, and wake A suspends
    // behind it (before its process read in the fixed order, after it in the
    // old one).
    let bus_guard = bus.write().await;
    let blocker = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("blocker").await }
    });
    tokio::task::yield_now().await;
    let wake_a = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.rehydrate_or_spawn("worker").await }
    });
    tokio::task::yield_now().await;

    // Another instance of the declaration registers, writes a newer value and
    // ends while wake A is held between its start and its registration.
    let writer_program = parse_program(LOST_UPDATE_WRITER_SRC);
    let mut writer = AgentProcess::new(
        agent_decl(&writer_program, "worker"),
        None,
        mock_providers(),
        None,
        writer_program,
        Some(storage.clone()),
        Some(registry.clone()),
        None,
    );
    let writer_id = writer.identity().instance_id;
    registry.write().await.register_with_id_with_context(
        writer_id,
        "worker",
        Some("worker"),
        writer.context().clone(),
    );
    writer
        .run()
        .await
        .expect("the other instance writes and ends cleanly");
    drop(writer);
    registry.write().await.unregister(&writer_id);

    drop(bus_guard);
    let (blocker, wake_a) = tokio::time::timeout(StdDuration::from_secs(2), async {
        let (blocker, wake_a) = tokio::join!(blocker, wake_a);
        (
            blocker.expect("blocker join").expect("blocker wake"),
            wake_a.expect("wake A join").expect("wake A"),
        )
    })
    .await
    .expect("both wakes must finish after the bus guard is released");
    assert!(!wake_a.was_already_live);
    assert_eq!(wake_a.agent_name, "worker");
    assert_eq!(blocker.agent_name, "blocker");

    tokio::time::timeout(StdDuration::from_secs(2), async {
        loop {
            if registry.read().await.find_by_name("worker").is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the agent woken by wake A must finish");

    let says: Vec<String> = tracer
        .captured_log()
        .into_iter()
        .filter_map(|(name, value)| {
            (name == "say").then(|| value["text"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    assert!(
        says.iter().any(|text| text == "note=new"),
        "the agent woken by A must see the newer value, got {says:?}"
    );
    assert!(
        !says.iter().any(|text| text == "note=old"),
        "the agent woken by A must not restore stale state, got {says:?}"
    );
    let stored: serde_json::Value = serde_json::from_str(
        &storage
            .get("agent:worker:memory")
            .unwrap()
            .expect("memory remains stored"),
    )
    .unwrap();
    assert_eq!(
        stored["note"]["value"]["Text"], "new",
        "the wake must not overwrite the newer stored value"
    );

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

async fn claim_held_blocks_wake_until_released(with_owner: bool) {
    let program = parse_program(WAKE_STATE_SRC);
    let (_dir, storage) = temp_storage();
    seed_valid_note_memory(&storage, "worker", "kept");
    let bus = EventBus::new_shared(None);
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = with_owner.then(RunOwner::new);
    let lifecycle = wake_lifecycle(
        &program,
        storage.clone(),
        bus.clone(),
        registry.clone(),
        owner,
    );

    let held = LiveStateClaim::acquire(storage.clone(), "worker").expect("claim is free");

    let err = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect_err("a held claim must refuse the wake");
    assert!(
        matches!(
            err,
            AgentLifecycleError::Storage(RuntimeError::DuplicateAgentState { ref agent })
                if agent == "worker"
        ),
        "expected duplicate-state storage error, got {err:?}"
    );
    assert_eq!(
        err.to_string(),
        "agent 'worker': a second live instance cannot share stored state"
    );
    assert!(
        registry.read().await.find_by_name("worker").is_empty(),
        "nothing may be registered when the claim is held"
    );
    assert_eq!(registry.read().await.len(), 0);
    assert_eq!(
        bus.read().await.subscriber_count("Hold"),
        0,
        "nothing may be subscribed when the claim is held"
    );

    drop(held);

    let handle = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect("wake after the claim is released");
    assert!(!handle.was_already_live);
    assert_eq!(handle.agent_name, "worker");
    assert_eq!(registry.read().await.find_by_name("worker").len(), 1);
    assert_eq!(bus.read().await.subscriber_count("Hold"), 1);

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

#[tokio::test]
async fn claim_held_blocks_wake_without_owner_until_released() {
    claim_held_blocks_wake_until_released(false).await;
}

#[tokio::test]
async fn claim_held_blocks_wake_with_owner_until_released() {
    claim_held_blocks_wake_until_released(true).await;
}

#[tokio::test]
async fn correlated_emit_with_damaged_stored_value_returns_error_and_publishes_nothing() {
    let program = parse_program(
        r#"event SlackMention
  thread_ts: Text

agent slack_specialist
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
  on SlackMention(thread_ts: Text)
    say "handled"

fn main
  emit SlackMention(thread_ts: "T1")
"#,
    );
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (_dir, storage) = temp_storage();
    storage
        .store("agent:slack_specialist:memory", "{ not memory json")
        .expect("seed damaged memory");
    storage
        .upsert_correlation("slack_specialist", "thread_ts", "T1", "slack_specialist")
        .expect("seed correlation");

    let blueprints = Arc::new(HashMap::from([(
        "slack_specialist".to_string(),
        blueprint_from(&program, "slack_specialist", Some(tracer.clone())),
    )]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));
    let driver = CorrelationDriver::new(
        storage.clone(),
        vec![CorrelationRegistration {
            agent_alias: "slack_specialist".into(),
            event_type: "SlackMention".into(),
            field_name: "thread_ts".into(),
            mode: ScheduleMode::Wake,
            emit: None,
        }],
    );
    let mut rx = bus
        .write()
        .await
        .subscribe("SlackMention", "listener", None);
    let executor = TaskExecutor::new(program, mock_providers(), Some(tracer))
        .with_stdout_echo(false)
        .with_event_bus(bus.clone())
        .with_storage(storage)
        .with_correlation(driver, lifecycle);

    let err = executor
        .run()
        .await
        .expect_err("damaged stored value must fail the correlated emit");
    assert!(
        matches!(
            err,
            RuntimeError::Storage { ref key, .. } if key == "agent:slack_specialist:memory"
        ),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(err.to_string().contains("agent:slack_specialist:memory"));
    assert!(
        rx.try_recv().is_err(),
        "no event may be published after a failed rehydrate"
    );
    assert_eq!(
        registry.read().await.len(),
        0,
        "nothing may stay registered after a failed rehydrate"
    );
    assert_eq!(
        bus.read().await.subscriber_count("SlackMention"),
        1,
        "only the foreign listener may remain subscribed"
    );
}

#[tokio::test]
async fn scheduled_wake_with_damaged_stored_value_reports_storage_error() {
    let program = parse_program(
        r#"event CheckDue
  n: Number

agent worker
  memory persistent
    note: Text
  schedule check
    when: every 30s
    mode: wake
    emit: CheckDue
  on CheckDue(n: Number)
    say "woke"
"#,
    );
    let decl = agent_decl(&program, "worker");
    let schedule = decl.schedules[0].node.clone();
    let clock = MockClock::new(0);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let (_dir, storage) = temp_storage();
    storage
        .store("agent:worker:memory", "{ not memory json")
        .expect("seed damaged memory");

    let blueprints = Arc::new(HashMap::from([(
        "worker".to_string(),
        blueprint_from(&program, "worker", Some(tracer.clone())),
    )]));
    let lifecycle = Arc::new(AgentLifecycle::new(
        blueprints,
        registry.clone(),
        bus.clone(),
        Some(storage.clone()),
        None,
    ));
    let mut rx = bus.write().await.subscribe("CheckDue", "listener", None);
    let regs = vec![ScheduleRegistration {
        agent: "worker".into(),
        schedule,
    }];
    let service = WakeService::new(
        regs.clone(),
        bus.clone(),
        storage.clone(),
        Arc::new(clock.clone()) as SharedClock,
        tracer.clone(),
        noop_budget(),
        fast_config(),
    )
    .with_lifecycle(lifecycle);
    service.reconcile().unwrap();
    clock.set(60_000);

    let outcome = service.fire_once(&regs[0]).await.unwrap();
    assert_eq!(outcome, FireOutcome::NoSubscribers);
    assert!(
        rx.try_recv().is_err(),
        "a failed scheduled wake must publish nothing"
    );
    assert_eq!(registry.read().await.len(), 0);
    assert_eq!(bus.read().await.subscriber_count("CheckDue"), 1);

    let state = storage
        .get_schedule_state("worker", "check")
        .unwrap()
        .unwrap();
    assert_eq!(state.last_status, ScheduleStatus::Error);
    assert_eq!(state.consecutive_errors, 1);
    assert!(state.next_run_at_ms > 60_000);
    assert!(state.claimed_by.is_none());
    assert!(state.claim_expires_at_ms.is_none());

    let log = tracer.captured_log();
    let rehydrate_failed = log
        .iter()
        .find(|(name, _)| name == "session_rehydrate_failed")
        .expect("session_rehydrate_failed must be traced");
    let rehydrate_error = rehydrate_failed.1["error"].as_str().unwrap_or_default();
    assert!(
        rehydrate_error.contains("agent:worker:memory"),
        "rehydrate failure must name the key, got {rehydrate_error}"
    );
    let errored: Vec<_> = log
        .iter()
        .filter(|(name, _)| name == "schedule_errored")
        .collect();
    assert_eq!(errored.len(), 1);
    let reason = errored[0].1["error"].as_str().unwrap_or_default();
    assert!(
        reason.contains("agent:worker:memory"),
        "schedule_errored must report the storage error, got {reason}"
    );
    assert_ne!(reason, "no subscribers");
    assert!(!log.iter().any(|(name, _)| name == "schedule_rehydrated"));
}
