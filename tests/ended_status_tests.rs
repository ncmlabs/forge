// Ended child agents keep their registry entry (#778) so `fn main` can read
// their result, but they report `ended` and do not count toward `max_agents`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::SystemConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{
    InstanceRegistry, InstanceStatus, ProcessState, SharedInstanceRegistry,
};
use forge::runtime::system::SystemRuntime;
use forge::runtime::warded::AgentBlueprint;

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn parse_system(src: &str) -> (SystemDecl, Program) {
    let program = parse_program(src);
    let system_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must contain a system declaration");
    (system_decl, program)
}

fn providers() -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new("mock"))
}

fn shared_registry() -> SharedInstanceRegistry {
    Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()))
}

const ENDED_CHILD_SOURCE: &str = r#"agent child
  on start
    say "child-done"
  if stuck for 3 turns
    say "stuck"

fn main
  spawn child as "c"
  found = find "c"
  say found.status
"#;

const RETIRE_CHILD_SOURCE: &str = r#"agent child
  on start
    say "child-done"
  if stuck for 3 turns
    say "stuck"

fn main
  spawn child as "c"
  retire "c"
"#;

const WAKE_SOURCE: &str = r#"event Wake
  n: Number

agent worker
  subscribe Wake
  on Wake(n: Number)
    say "woke"
"#;

const SINGLE_AGENT_SYSTEM: &str = r#"agent worker
  on start
    say "worker-start"

system single
  use
    w: worker
"#;

/// Spawn a real child inline from `fn main` into `registry`; it finishes before
/// `run` returns, leaving its ended registry entry behind.
async fn spawn_ended_child(registry: &SharedInstanceRegistry) {
    let executor = TaskExecutor::new(parse_program(ENDED_CHILD_SOURCE), providers(), None)
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone());
    executor.run().await.expect("child spawn run succeeds");
    let info = registry
        .read()
        .await
        .find_by_alias("c")
        .expect("ended child entry stays registered");
    assert_eq!(
        info.process_state(),
        ProcessState::Ended,
        "the spawned child has ended"
    );
}

#[tokio::test]
async fn ended_child_reports_ended_status_in_find_and_inspect() {
    let registry = shared_registry();
    let executor = TaskExecutor::new(parse_program(ENDED_CHILD_SOURCE), providers(), None)
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone());

    executor.run().await.expect("run succeeds");

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|line| line == "ended"),
        "find must report status ended, got: {outputs:?}"
    );
    let info = registry
        .read()
        .await
        .find_by_alias("c")
        .expect("ended child entry stays registered");
    assert_eq!(info.status, InstanceStatus::Ended);
    assert_eq!(info.to_json_summary()["status"], "ended");
}

#[tokio::test]
async fn system_spawn_ignores_ended_child_for_max_agents() {
    let registry = shared_registry();
    spawn_ended_child(&registry).await;

    let (system_decl, program) = parse_system(SINGLE_AGENT_SYSTEM);
    let config = SystemConfig {
        max_agents: Some(1),
        max_memory_mb: None,
        inbox_capacity: None,
    };
    let runtime = SystemRuntime::new(&system_decl, &program, providers(), None, Some(&config))
        .expect("system builds")
        .with_shared_infrastructure(EventBus::new_shared(None), registry);

    let started = tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system start returned");
    assert!(
        started.is_ok(),
        "an ended child must not count toward max_agents: {started:?}"
    );
}

#[tokio::test]
async fn wake_ignores_ended_child_for_max_agents() {
    let registry = shared_registry();
    spawn_ended_child(&registry).await;

    let program = parse_program(WAKE_SOURCE);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == "worker" => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("worker declaration");
    let blueprint = AgentBlueprint {
        decl,
        states: None,
        program: program.clone(),
        registry: providers(),
        tracer: None,
        skill_executor: None,
        source: None,
    };
    let lifecycle = AgentLifecycle::new(
        Arc::new(HashMap::from([("worker".to_string(), blueprint)])),
        registry.clone(),
        EventBus::new_shared(None),
        None,
        Some(1),
    );

    let handle = tokio::time::timeout(
        Duration::from_secs(5),
        lifecycle.rehydrate_or_spawn("worker"),
    )
    .await
    .expect("wake returned")
    .expect("an ended child must not block a wake at max_agents");
    assert!(!handle.was_already_live);

    let handles = registry.write().await.abort_detached();
    for handle in handles {
        let _ = handle.await;
    }
}

#[tokio::test]
async fn retire_by_alias_removes_ended_child_entry() {
    let registry = shared_registry();
    let executor = TaskExecutor::new(parse_program(RETIRE_CHILD_SOURCE), providers(), None)
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone());

    executor.run().await.expect("retire run succeeds");

    assert!(
        registry.read().await.find_by_alias("c").is_none(),
        "retire by alias must remove the ended child's entry"
    );
}
