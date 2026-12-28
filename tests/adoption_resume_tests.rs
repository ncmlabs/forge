// Regression tests for #601: `forge run` resumes stored agent state.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::agent_lifecycle::{AgentLifecycle, AgentLifecycleError};
use forge::runtime::confidence::ConfidentValue;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::InstanceRegistry;
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::warded::{AgentBlueprint, WardedRuntime};
use forge::tracer::Tracer;

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn warden_decl_for(program: &Program, name: &str) -> forge::ast::WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .expect("warden decl")
}

fn system_decl_for(program: &Program) -> SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("system decl")
}

async fn run_with_storage(
    src: &str,
    storage_path: &Path,
    tracer: Option<Tracer>,
) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    let storage = Arc::new(ForgeStorage::open(storage_path).expect("open storage"));
    let executor = TaskExecutor::new(parse_program(src), mock_providers(), tracer)
        .with_stdout_echo(false)
        .with_storage(storage);
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result, outputs)
}

async fn run_without_storage(
    src: &str,
    tracer: Option<Tracer>,
) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    let executor =
        TaskExecutor::new(parse_program(src), mock_providers(), tracer).with_stdout_echo(false);
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result, outputs)
}

fn restored_events(tracer: &Tracer) -> Vec<serde_json::Value> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "agent_state_restored")
        .map(|(_, payload)| payload)
        .collect()
}

const UNSUPERVISED_SYSTEM: &str = r#"event Init
  n: Number

states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
    count: Number
  subscribe Init
  on start
    say "worker_start note={memory.note} count={memory.count} lifecycle={lifecycle}"
    if lifecycle == ready
      retire

  on Init(n: Number)
    requires lifecycle == waiting on fail: give "already"
    memory.note = "saved"
    memory.count = memory.count + 1
    transition to ready
    retire

agent driver
  on start
    emit Init(n: 1)

system resume_system
  use
    w: worker
    d: driver
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupervised_system_resumes_memory_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let t1 = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(UNSUPERVISED_SYSTEM, &store_path, Some(t1.clone())).await;
    result.expect("run 1 should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "worker_start note= count=0 lifecycle=waiting"),
        "run 1 must start fresh, got {outputs:?}"
    );
    assert!(
        restored_events(&t1).is_empty(),
        "run 1 restored nothing and must not trace a restore"
    );

    let t2 = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(UNSUPERVISED_SYSTEM, &store_path, Some(t2.clone())).await;
    result.expect("run 2 should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "worker_start note=saved count=1 lifecycle=ready"),
        "run 2 must see restored memory and lifecycle, got {outputs:?}"
    );
    let restores = restored_events(&t2);
    assert_eq!(restores.len(), 1, "one restore event per restored agent");
    assert_eq!(restores[0]["agent"], "worker");
    assert_eq!(restores[0]["lifecycle_state"], "ready");
    assert_eq!(
        restores[0]["memory_keys_restored"],
        serde_json::json!(["count", "note"])
    );
}

const WARDEN_SYSTEM: &str = r#"event Init
  n: Number

states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
    count: Number
  subscribe Init
  on start
    say "worker_start note={memory.note} count={memory.count} lifecycle={lifecycle}"
    if lifecycle == ready
      retire

  on Init(n: Number)
    requires lifecycle == waiting on fail: give "already"
    memory.note = "saved"
    memory.count = memory.count + 1
    transition to ready
    retire

agent driver
  on start
    emit Init(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system warded_resume
  use
    w: worker
    d: driver
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_supervised_agent_resumes_memory_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(WARDEN_SYSTEM, &store_path, None).await;
    result.expect("run 1 should succeed");

    let tracer = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(WARDEN_SYSTEM, &store_path, Some(tracer.clone())).await;
    result.expect("run 2 should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "worker_start note=saved count=1 lifecycle=ready"),
        "run 2 must see restored memory and lifecycle, got {outputs:?}"
    );
    assert_eq!(restored_events(&tracer).len(), 1);
}

const WARDEN_RESTART_SYSTEM: &str = r#"event Kick
  n: Number

event Die
  n: Number

states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
    count: Number
  subscribe Kick
  subscribe Die
  on start
    say "worker_start note={memory.note} count={memory.count} lifecycle={lifecycle}"
    if lifecycle == ready
      retire

  on Kick(n: Number)
    requires lifecycle == waiting on fail: give "already"
    memory.note = "saved"
    memory.count = memory.count + 1
    transition to ready
    emit Die(n: 1)

  on Die(n: Number)
    requires n < 0 on fail: crash
    say "survived"

agent driver
  on start
    emit Kick(n: 1)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system restart_resume
  use
    w: worker
    d: driver
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_restarted_by_warden_after_crash_restores_state() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let tracer1 = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(WARDEN_RESTART_SYSTEM, &store_path, Some(tracer1.clone())).await;
    result.expect("run 1 should recover from the crash");
    assert!(
        outputs
            .iter()
            .any(|line| line == "worker_start note=saved count=1 lifecycle=ready"),
        "the restarted agent must restore the state written before the crash, got {outputs:?}"
    );
    let started = tracer1
        .captured_log()
        .iter()
        .filter(|(name, value)| name == "AgentStarted" && value["agent"].as_str() == Some("worker"))
        .count();
    assert!(
        started >= 2,
        "expected an initial start and a warden restart"
    );

    let tracer2 = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(WARDEN_RESTART_SYSTEM, &store_path, Some(tracer2.clone())).await;
    result.expect("run 2 should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "worker_start note=saved count=1 lifecycle=ready"),
        "a fresh executor must restore the state, got {outputs:?}"
    );
    assert_eq!(restored_events(&tracer2).len(), 1);
}

const SPAWNED_FROM_MAIN: &str = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
    count: Number
  on start
    requires lifecycle == waiting on fail: silent
    memory.note = "saved"
    memory.count = memory.count + 1
    transition to ready

fn main
  spawn worker as "w"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_from_fn_main_resumes_memory_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(SPAWNED_FROM_MAIN, &store_path, None).await;
    result.expect("run 1 should succeed");

    {
        let storage = ForgeStorage::open(&store_path).unwrap();
        assert_eq!(
            storage.get("agent:worker:lifecycle").unwrap().as_deref(),
            Some("ready")
        );
        let memory = storage
            .get("agent:worker:memory")
            .unwrap()
            .expect("memory must be written");
        assert!(memory.contains("saved"), "memory={memory}");
    }

    let tracer = Tracer::with_capture();
    let (result, _) = run_with_storage(SPAWNED_FROM_MAIN, &store_path, Some(tracer.clone())).await;
    result.expect("run 2 should succeed");
    let restores = restored_events(&tracer);
    assert_eq!(restores.len(), 1);
    assert_eq!(restores[0]["agent"], "worker");
    assert_eq!(restores[0]["lifecycle_state"], "ready");
    assert_eq!(
        restores[0]["memory_keys_restored"],
        serde_json::json!(["count", "note"])
    );
}

const TERMINAL_RUN1: &str = r#"states Phase
  waiting -> closed

agent worker
  lifecycle: Phase
  memory persistent
    count: Number
  on start
    requires lifecycle == waiting on fail: silent
    memory.count = memory.count + 1
    transition to closed

system resume_terminal
  use
    w: worker
"#;

const TERMINAL_RUN2: &str = r#"states Phase
  waiting -> closed

agent worker
  lifecycle: Phase
  memory persistent
    count: Number
  on start
    say "restored lifecycle={lifecycle} count={memory.count}"

system resume_terminal
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_lifecycle_state_survives_restore() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(TERMINAL_RUN1, &store_path, None).await;
    result.expect("run 1 should succeed");

    let (result, outputs) = run_with_storage(TERMINAL_RUN2, &store_path, None).await;
    result.expect("run 2 should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "restored lifecycle=closed count=1"),
        "terminal lifecycle state must survive restore, got {outputs:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_spawn_of_restored_agent_traces_no_restore_or_row() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(TERMINAL_RUN1, &store_path, None).await;
    result.expect("run 1 should persist state");

    // A normal start still traces the restore once and creates one row.
    let normal = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(TERMINAL_RUN2, &store_path, Some(normal.clone())).await;
    result.expect("normal resume should succeed");
    assert!(
        outputs
            .iter()
            .any(|line| line == "restored lifecycle=closed count=1"),
        "normal resume must restore state, got {outputs:?}"
    );
    assert_eq!(
        restored_events(&normal).len(),
        1,
        "a normal start must trace agent_state_restored once"
    );
    assert_eq!(
        normal.stats().snapshot().by_agent.len(),
        1,
        "a normal start must create the worker's summary row"
    );

    // A refused spawn never runs: neither the restore frame nor its row exists.
    let program = parse_program(TERMINAL_RUN2);
    let decl = system_decl_for(&program);
    let storage = Arc::new(ForgeStorage::open(&store_path).expect("open storage"));
    let refused = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &decl,
        &program,
        mock_providers(),
        Some(refused.clone()),
        None,
    )
    .expect("system runtime builds")
    .with_shared_storage(storage);
    let owner = runtime.run_owner().clone();
    owner.seal();

    let err = tokio::time::timeout(std::time::Duration::from_secs(5), runtime.start())
        .await
        .expect("a refused start must return")
        .expect_err("a stopped owner must refuse the spawn");
    assert!(
        err.to_string().contains("spawn refused"),
        "expected the stopped-run refusal, got {err:?}"
    );
    assert!(
        restored_events(&refused).is_empty(),
        "a refused spawn traced a restore: {:?}",
        restored_events(&refused)
    );
    assert!(
        refused.stats().snapshot().by_agent.is_empty(),
        "a refused spawn left a by_agent row: {:?}",
        refused.stats().snapshot().by_agent
    );
}

const TRANSITION_THEN_RETIRE: &str = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    count: Number
  on start
    requires lifecycle == waiting on fail: silent
    memory.count = memory.count + 1
    transition to ready
    retire

system retire_system
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transition_then_retire_in_one_handler_persists_new_state() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(TRANSITION_THEN_RETIRE, &store_path, None).await;
    result.expect("run should succeed");

    let storage = ForgeStorage::open(&store_path).unwrap();
    assert_eq!(
        storage.get("agent:worker:lifecycle").unwrap().as_deref(),
        Some("ready")
    );
    let memory = storage
        .get("agent:worker:memory")
        .unwrap()
        .expect("memory must be persisted on retire");
    let memory_json: serde_json::Value =
        serde_json::from_str(&memory).expect("memory must be valid JSON");
    assert_eq!(
        memory_json["count"]["value"]["Number"].as_f64(),
        Some(1.0),
        "stored memory must hold the new count value: {memory_json}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_storage_runs_fresh_both_times() {
    let (result1, outputs1) = run_without_storage(UNSUPERVISED_SYSTEM, None).await;
    result1.expect("run 1 should succeed");
    let (result2, outputs2) = run_without_storage(UNSUPERVISED_SYSTEM, None).await;
    result2.expect("run 2 should succeed");
    for outputs in [&outputs1, &outputs2] {
        assert!(
            outputs
                .iter()
                .any(|line| line == "worker_start note= count=0 lifecycle=waiting"),
            "no storage means fresh state every run, got {outputs:?}"
        );
    }
}

const TWO_ALIASES: &str = r#"agent worker
  memory persistent
    count: Number
  on start
    say "worker"

system duplicate_aliases
  use
    a: worker
    b: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_aliases_rejected_before_write_with_storage() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(TWO_ALIASES, &store_path, None).await;
    let err = result.expect_err("a second live instance of worker must be rejected");
    assert_eq!(
        err.to_string(),
        "agent 'worker': a second live instance cannot share stored state"
    );
    assert!(matches!(
        err,
        RuntimeError::DuplicateAgentState { ref agent } if agent == "worker"
    ));

    let storage = ForgeStorage::open(&store_path).unwrap();
    assert_eq!(
        storage.list("agent:worker").unwrap(),
        Vec::<String>::new(),
        "identity rejection must happen before any write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_aliases_run_as_before_without_storage() {
    let (result, outputs) = run_without_storage(TWO_ALIASES, None).await;
    result.expect("without storage duplicate aliases remain allowed");
    assert_eq!(
        outputs
            .iter()
            .filter(|line| line.as_str() == "worker")
            .count(),
        2
    );
}

const SPAWN_LIVE: &str = r#"event Kick
  n: Number

agent worker
  memory persistent
    count: Number
    marker: Text
  subscribe Kick
  on Kick(n: Number)
    say "worker kick marker={memory.marker}"
    retire

agent parent
  on start
    spawn worker as "child"
      with memory marker: "second"
    emit Kick(n: 1)

system spawn_live
  use
    w: worker
    p: parent
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_of_live_declaration_rejected_with_storage() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let (result, _) = run_with_storage(SPAWN_LIVE, &store_path, None).await;
    let err = result.expect_err("spawning an already-live declaration must be rejected");
    assert_eq!(
        err.to_string(),
        "agent 'worker': a second live instance cannot share stored state"
    );
    let storage = ForgeStorage::open(&store_path).unwrap();
    assert_eq!(storage.list("agent:worker").unwrap(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_of_live_declaration_allowed_without_storage() {
    let (result, outputs) = run_without_storage(SPAWN_LIVE, None).await;
    result.expect("without storage spawning another instance remains allowed");
    assert!(
        outputs.iter().any(|line| line == "worker kick marker="),
        "the bound instance must run without the child marker, got {outputs:?}"
    );
    assert_eq!(
        outputs
            .iter()
            .filter(|line| line.as_str() == "worker kick marker=second")
            .count(),
        1,
        "only the second (spawned) instance must print the marker, got {outputs:?}"
    );
}

const CORRUPT_MEMORY_SYSTEM: &str = r#"agent worker
  memory persistent
    note: Text
  on start
    say "note={memory.note}"

system corrupt_store
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_stored_memory_surfaces_error_naming_key() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    {
        let storage = ForgeStorage::open(&store_path).unwrap();
        storage
            .store("agent:worker:memory", "{ definitely not memory json")
            .unwrap();
    }
    let tracer = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(CORRUPT_MEMORY_SYSTEM, &store_path, Some(tracer.clone())).await;
    let err = result.expect_err("corrupt stored memory must not silently start fresh");
    assert!(
        matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:memory"),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(
        err.to_string().contains("agent:worker:memory"),
        "error must name the key: {err}"
    );
    assert!(
        outputs.is_empty(),
        "handler must not run after a restore failure, got {outputs:?}"
    );
    let storage_errors: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "storage_error")
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(
        storage_errors.len(),
        1,
        "one trace event for the surfaced error"
    );
    assert_eq!(storage_errors[0]["key"], "agent:worker:memory");
    assert_eq!(storage_errors[0]["agent"], "worker");
}

const CORRUPT_LIFECYCLE_SYSTEM: &str = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  on start
    say "note={memory.note}"

system corrupt_lifecycle
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_stored_lifecycle_surfaces_error_naming_key() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    {
        let storage = ForgeStorage::open(&store_path).unwrap();
        storage
            .store("agent:worker:lifecycle", "not-a-declared-state")
            .unwrap();
    }
    let tracer = Tracer::with_capture();
    let (result, outputs) =
        run_with_storage(CORRUPT_LIFECYCLE_SYSTEM, &store_path, Some(tracer.clone())).await;
    let err = result.expect_err("corrupt stored lifecycle must not silently start fresh");
    assert!(
        matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:lifecycle"),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(err.to_string().contains("agent:worker:lifecycle"));
    assert!(outputs.is_empty());
    let storage_errors: Vec<_> = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "storage_error")
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(storage_errors.len(), 1);
    assert_eq!(storage_errors[0]["key"], "agent:worker:lifecycle");
}

#[test]
fn cli_run_resumes_with_storage_and_stays_fresh_without() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/adoption/resume.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let hello = format!("{root}/examples/basics/hello.forge");
    let tmp = tempfile::tempdir().unwrap();
    let storage_root = tmp.path().join("storage");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let run = |args: &[&str], with_storage: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.current_dir(&cwd);
        cmd.env("FORGE_CONFIG", &mock_config);
        cmd.env("HOME", &home);
        cmd.env("FORGE_MOCK", "1");
        cmd.env_remove("FORGE_PROVIDER");
        cmd.env_remove("FORGE_OUTPUT");
        cmd.env_remove("FORGE_TRACE");
        if with_storage {
            cmd.env("FORGE_STORAGE_ROOT", &storage_root);
        } else {
            cmd.env_remove("FORGE_STORAGE_ROOT");
        }
        cmd.args(args).output().expect("run forge binary")
    };

    let first = run(&["run", &fixture], true);
    assert!(
        first.status.success(),
        "storage run 1 failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_out = String::from_utf8_lossy(&first.stdout);
    assert!(first_out.contains("count=0 note="), "stdout={first_out}");

    let second = run(&["run", &fixture], true);
    assert!(
        second.status.success(),
        "storage run 2 failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let second_out = String::from_utf8_lossy(&second.stdout);
    assert!(
        second_out.contains("count=1 note=kept"),
        "second run must resume stored value, stdout={second_out}"
    );

    let warning = "warning: agent 'keeper' declares persistent memory but no storage is configured; set FORGE_STORAGE_ROOT or [storage] root";
    let fresh1 = run(&["run", &fixture], false);
    assert!(
        fresh1.status.success(),
        "fresh run 1 failed: {}",
        String::from_utf8_lossy(&fresh1.stderr)
    );
    assert!(String::from_utf8_lossy(&fresh1.stdout).contains("count=0 note="));
    assert_eq!(
        String::from_utf8_lossy(&fresh1.stderr)
            .matches(warning)
            .count(),
        1,
        "persistent-memory warning must appear once per run: {}",
        String::from_utf8_lossy(&fresh1.stderr)
    );
    let fresh2 = run(&["run", &fixture], false);
    assert!(fresh2.status.success());
    assert!(String::from_utf8_lossy(&fresh2.stdout).contains("count=0 note="));
    assert!(
        !cwd.join(".forge-data").exists(),
        "no legacy storage directory may be created"
    );

    let plain = run(&["run", &hello], false);
    assert!(plain.status.success());
    assert!(!String::from_utf8_lossy(&plain.stderr).contains(warning));
    assert!(!cwd.join(".forge-data").exists());
}

#[test]
fn cli_run_resumes_seeded_default_sessions_directory() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let hello = format!("{root}/examples/basics/hello.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let sessions = work.join(".forge-data").join("sessions");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let state_path = sessions.join("seeded-session.json");
    let seeded = serde_json::json!({
        "id": "seeded-session",
        "config": {
            "name": "seeded",
            "agent": "fake-agent",
            "prompt": null,
            "tools": [],
            "timeout_secs": null,
            "budget_usd": null,
            "gives": null,
            "cancel_timeout_secs": 5,
            "working_dir": null
        },
        "status": "Running",
        "external_session_id": null,
        "process_id": null,
        "started_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "cost_usd": 0.0,
        "budget_exceeded": false,
        "latest_progress": null,
        "progress_events": [],
        "output": null,
        "error": null
    });
    std::fs::write(&state_path, serde_json::to_string_pretty(&seeded).unwrap()).unwrap();
    let before = std::fs::read_to_string(&state_path).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(&work)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", &home)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .args(["run", &hello]);
    let output = cmd.output().expect("run forge binary");
    assert!(
        output.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let after = std::fs::read_to_string(&state_path).unwrap();
    assert_ne!(
        after, before,
        "startup resume must rewrite the seeded session"
    );
    let after_json: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert_eq!(after_json["status"], "Failed");
    assert!(
        after_json["error"]
            .as_str()
            .is_some_and(|e| e.contains("unknown session driver")),
        "resume failure must be recorded: {after_json}"
    );

    let empty = tmp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(&empty)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", &home)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .args(["run", &hello]);
    let output = cmd.output().expect("run forge binary");
    assert!(
        output.status.success(),
        "empty-dir run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_dir(&empty).unwrap().count(),
        0,
        "an empty directory must stay empty when no storage or sessions exist"
    );
}

#[test]
fn cli_run_with_session_using_agent_recovers_seeded_session_once() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let sessions = work.join(".forge-data").join("sessions");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let state_path = sessions.join("seeded-session.json");
    let seeded = serde_json::json!({
        "id": "seeded-session",
        "config": {
            "name": "seeded",
            "agent": "fake-agent",
            "prompt": null,
            "tools": [],
            "timeout_secs": null,
            "budget_usd": null,
            "gives": null,
            "cancel_timeout_secs": 5,
            "working_dir": null
        },
        "status": "Running",
        "external_session_id": null,
        "process_id": null,
        "started_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "cost_usd": 0.0,
        "budget_exceeded": false,
        "latest_progress": null,
        "progress_events": [],
        "output": null,
        "error": null
    });
    std::fs::write(&state_path, serde_json::to_string_pretty(&seeded).unwrap()).unwrap();
    let program_path = work.join("session_agent.forge");
    std::fs::write(
        &program_path,
        "agent client\n  on start\n    status = session.status(\"seeded-session\")\n    say \"status={status}\"\n\nsystem session_use\n  use\n    c: client\n",
    )
    .unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(&work)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", &home)
        .env("FORGE_MOCK", "1")
        .env("FORGE_TRACE", "1")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .args(["run", &program_path.to_string_lossy()]);
    let output = cmd.output().expect("run forge binary");
    assert!(
        output.status.success(),
        "session-using run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The agent's lazy manager only creates a manager; it does not call
    // resume_all(), so it does not load the seeded session state that startup
    // recovery handled. (Agent-executor session visibility is unchanged and
    // tracked in #615.)
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("status=unknown session: seeded-session"),
        "expected the queried status to report the unloaded session, got stdout={stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("\"event\":\"session_resume_attempted\"")
            .count(),
        1,
        "startup recovery must run exactly once: {stderr}"
    );
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(after["status"], "Failed");
}

#[test]
fn cli_run_reports_storage_root_in_use_by_another_process() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/adoption/resume.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let storage_root = tmp.path().join("shared-root");
    std::fs::create_dir_all(&storage_root).unwrap();
    let holder = ForgeStorage::open(&storage_root.join("store.redb")).expect("hold store lock");

    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(&work)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", &home)
        .env("FORGE_MOCK", "1")
        .env("FORGE_STORAGE_ROOT", &storage_root)
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .args(["run", "--json", &fixture]);
    let output = cmd.output().expect("run forge binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"));
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "run");
    assert_eq!(doc["error"]["type"], "runtime");
    let expected = format!(
        "storage root '{}' is in use by another forge process; use a different FORGE_STORAGE_ROOT or stop that process",
        storage_root.display()
    );
    assert_eq!(doc["error"]["message"], expected);
    drop(holder);
}

#[test]
fn cli_pool_run_without_storage_leaves_empty_directory_empty() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/pool_say.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(&work)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", &home)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .args(["run", &fixture]);
    let output = cmd.output().expect("run forge binary");
    assert!(
        output.status.success(),
        "pool run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("pool done"),
        "stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        std::fs::read_dir(&work).unwrap().count(),
        0,
        "a no-storage pool run must not create files or .forge-data"
    );
}

#[test]
fn cli_config_storage_root_opts_in() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/adoption/resume.forge");
    let tmp = tempfile::tempdir().unwrap();
    let configured_root = tmp.path().join("configured-root");
    let config_path = tmp.path().join("forge.config.toml");
    let root_toml = configured_root.display().to_string().replace('\\', "/");
    std::fs::write(
        &config_path,
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"{root_toml}\"\n"
        ),
    )
    .unwrap();
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let run = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.current_dir(&work)
            .env("FORGE_CONFIG", &config_path)
            .env("HOME", &home)
            .env("FORGE_MOCK", "1")
            .env_remove("FORGE_STORAGE_ROOT")
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_TRACE")
            .args(["run", &fixture]);
        cmd.output().expect("run forge binary")
    };

    let first = run();
    assert!(
        first.status.success(),
        "first config-root run failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(String::from_utf8_lossy(&first.stdout).contains("count=0 note="));
    assert!(
        !String::from_utf8_lossy(&first.stderr).contains("no storage is configured"),
        "configured [storage] root must not warn: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let second = run();
    assert!(
        second.status.success(),
        "second config-root run failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("count=1 note=kept"),
        "stdout={}",
        String::from_utf8_lossy(&second.stdout)
    );
    assert!(configured_root.join("store.redb").exists());
    assert!(!work.join(".forge-data").exists());
}

#[test]
fn cli_two_storage_roots_are_isolated() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/adoption/resume.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let root_a = tmp.path().join("root-a");
    let root_b = tmp.path().join("root-b");
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let run = |storage_root: &std::path::Path| -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.current_dir(&work)
            .env("FORGE_CONFIG", &mock_config)
            .env("HOME", &home)
            .env("FORGE_MOCK", "1")
            .env("FORGE_STORAGE_ROOT", storage_root)
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_TRACE")
            .args(["run", &fixture]);
        let output = cmd.output().expect("run forge binary");
        assert!(
            output.status.success(),
            "run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    assert!(run(&root_a).contains("count=0 note="));
    assert!(
        run(&root_b).contains("count=0 note="),
        "root B must not see root A's stored state"
    );
    assert!(run(&root_a).contains("count=1 note=kept"));
    assert!(run(&root_b).contains("count=1 note=kept"));
}

#[test]
fn cli_manifest_run_resumes_stored_state() {
    use std::process::Command;

    let root = env!("CARGO_MANIFEST_DIR");
    let fixture = format!("{root}/tests/fixtures/adoption/resume.forge");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let storage_root = tmp.path().join("storage");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::copy(&fixture, project.join("main.forge")).unwrap();
    std::fs::write(
        project.join("forge.project.toml"),
        "[project]\nname = \"resume-manifest\"\nversion = \"0.1.0\"\ndescription = \"resume manifest fixture\"\n\n[build]\nentry = \"main.forge\"\n",
    )
    .unwrap();

    let run = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.current_dir(&project)
            .env("FORGE_CONFIG", &mock_config)
            .env("HOME", &home)
            .env("FORGE_MOCK", "1")
            .env("FORGE_STORAGE_ROOT", &storage_root)
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_TRACE")
            .args(["run", "--manifest", "forge.project.toml"]);
        cmd.output().expect("run forge binary")
    };

    let first = run();
    assert!(
        first.status.success(),
        "manifest run 1 failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(String::from_utf8_lossy(&first.stdout).contains("count=0 note="));

    let second = run();
    assert!(
        second.status.success(),
        "manifest run 2 failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("count=1 note=kept"),
        "stdout={}",
        String::from_utf8_lossy(&second.stdout)
    );
}

#[tokio::test]
async fn wake_rejects_corrupt_stored_memory_without_registering() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    storage
        .store("agent:worker:memory", "{ not memory json")
        .unwrap();

    let src = r#"agent worker
  memory persistent
    note: Text
  on Wake
    say "woke"
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");
    let mut blueprints = HashMap::new();
    blueprints.insert(
        "worker".to_string(),
        AgentBlueprint {
            decl,
            states: None,
            program: program.clone(),
            registry: mock_providers(),
            tracer: None,
            skill_executor: None,
            shared_knowledge_store: None,
        },
    );
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
    let lifecycle = AgentLifecycle::new(
        Arc::new(blueprints),
        registry.clone(),
        bus,
        Some(storage),
        None,
    );

    let err = lifecycle
        .rehydrate_or_spawn("worker")
        .await
        .expect_err("corrupt stored memory must fail the wake");
    assert!(
        matches!(
            err,
            AgentLifecycleError::Storage(RuntimeError::Storage { ref key, .. })
                if key == "agent:worker:memory"
        ),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(err.to_string().contains("agent:worker:memory"));
    assert!(
        registry.read().await.find_by_name("worker").is_empty(),
        "a failed wake must not register an instance"
    );
}

#[tokio::test]
async fn send_style_dispatch_rejects_corrupt_memory_before_handler() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    storage
        .store("agent:worker:memory", "{ not memory json")
        .unwrap();
    storage.store("agent:worker:lifecycle", "closed").unwrap();

    let src = r#"states Phase
  waiting -> closed

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  on report
    requires lifecycle == closed on fail: give "wrong"
    give "closed={lifecycle} note={memory.note}"
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");
    let states = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::States(s) => Some(s.clone()),
            _ => None,
        })
        .expect("states decl");
    let agent = AgentProcess::new(
        decl,
        Some(&states),
        mock_providers(),
        None,
        program,
        Some(storage),
        None,
        None,
    );
    for _ in 0..2 {
        let err = agent
            .dispatch("report", HashMap::new())
            .await
            .expect_err("direct dispatch must fail on corrupt persistent memory");
        assert!(
            matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:memory"),
            "expected Storage error for agent:worker:memory, got: {err:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warded_storage_error_bypasses_escalate_policy() {
    let tracer = Tracer::with_capture();
    let src = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  on start
    say "started"

warden boss
  manages [worker]
  on crash: escalate, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
"#;
    let program = parse_program(src);
    let warden = warden_decl_for(&program, "boss");
    let mut runtime = WardedRuntime::new(warden, &program, mock_providers(), Some(tracer.clone()));
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
    // Deterministic injection: corrupt the stored lifecycle value read on
    // agent construction; the agent task fails with a storage error.
    storage
        .store("agent:worker:lifecycle", "not-a-declared-state")
        .unwrap();
    runtime.set_storage(storage);
    runtime.spawn_all().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), runtime.run())
        .await
        .expect("warded run must finish");
    let err = result.expect_err("storage error must not be absorbed by escalate");
    assert!(
        matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:lifecycle"),
        "expected storage error naming the key, got {err:?}"
    );
    assert!(err.to_string().contains("agent:worker:lifecycle"));
    assert!(
        !tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "ward_action"
                && value["response"].as_str() == Some("Escalate")),
        "escalate policy must not run for a storage error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warded_storage_error_on_restart_is_not_restarted_again() {
    let tracer = Tracer::with_capture();
    let src = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  subscribe Trigger
  on Trigger
    say missing_variable

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 10s then escalate
"#;
    let program = parse_program(src);
    let warden = warden_decl_for(&program, "boss");
    let mut runtime = WardedRuntime::new(warden, &program, mock_providers(), Some(tracer.clone()));
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
    runtime.set_storage(storage.clone());
    runtime.spawn_all().await.unwrap();
    let bus = runtime.event_bus().clone();
    let registry = runtime.instance_registry().clone();
    for _ in 0..200 {
        if !registry.read().await.find_by_name("worker").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !registry.read().await.find_by_name("worker").is_empty(),
        "worker must start before the crash"
    );

    // Deterministic injection: corrupt the stored lifecycle value that the
    // warden's restart reads.
    storage
        .store("agent:worker:lifecycle", "not-a-declared-state")
        .unwrap();
    bus.read().await.publish(&EventPayload {
        event_name: "Trigger".to_string(),
        args: vec![],
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), runtime.run())
        .await
        .expect("warded run must finish");
    let err = result.expect_err("storage error on restart must end the warded run");
    assert!(
        matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:lifecycle"),
        "expected storage error naming the key, got {err:?}"
    );
    let restarts = tracer
        .captured_log()
        .iter()
        .filter(|(name, value)| {
            name == "ward_action" && value["response"].as_str() == Some("Restart")
        })
        .count();
    assert_eq!(
        restarts, 1,
        "storage error must not trigger another restart"
    );
}

#[tokio::test]
async fn stuck_policy_transition_then_retire_stores_new_state() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    let src = r#"states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  on ping
    give "same"

  if stuck for 3 turns
    transition to ready
    retire
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent decl");
    let states = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::States(s) => Some(s.clone()),
            _ => None,
        })
        .expect("states decl");
    let agent = AgentProcess::new(
        decl,
        Some(&states),
        mock_providers(),
        None,
        program,
        Some(storage.clone()),
        None,
        None,
    );
    agent.dispatch("ping", HashMap::new()).await.unwrap();
    agent.dispatch("ping", HashMap::new()).await.unwrap();
    let result = agent.dispatch("ping", HashMap::new()).await;
    assert!(
        matches!(result, Err(RuntimeError::RetireSignal)),
        "stuck policy retire must return RetireSignal, got {result:?}"
    );
    assert_eq!(
        storage.get("agent:worker:lifecycle").unwrap().as_deref(),
        Some("ready")
    );
}
