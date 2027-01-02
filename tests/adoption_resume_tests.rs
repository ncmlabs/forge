// Regression tests for #601: `forge run` resumes stored agent state.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::{validate_stored_agent_state, AgentProcess};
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
            source: None,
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
async fn dispatch_refuses_corrupt_memory_even_with_valid_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    storage
        .store("agent:worker:memory", "{ not memory json")
        .unwrap();
    storage.store("agent:worker:lifecycle", "closed").unwrap();
    let before = (
        storage.get("agent:worker:memory").unwrap(),
        storage.get("agent:worker:lifecycle").unwrap(),
    );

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
        Some(storage.clone()),
        None,
        None,
    );
    let first = agent
        .dispatch("report", HashMap::new())
        .await
        .expect_err("corrupt stored memory must refuse dispatch");
    let second = agent
        .dispatch("report", HashMap::new())
        .await
        .expect_err("corrupt stored memory must refuse every dispatch");
    assert_eq!(
        first.to_string(),
        second.to_string(),
        "two dispatches in one process must return the same error"
    );
    assert_refusal_error(&first, "agent:worker:memory", "line 1 column", &store_path);
    assert!(
        agent.outputs().is_empty(),
        "handler must not run: {:?}",
        agent.outputs()
    );
    drop(agent);
    assert_eq!(
        (
            storage.get("agent:worker:memory").unwrap(),
            storage.get("agent:worker:lifecycle").unwrap(),
        ),
        before,
        "stored bytes must stay unchanged after refusal and process end"
    );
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
    // agent construction; the warden rejects the start before spawning it.
    storage
        .store("agent:worker:lifecycle", "not-a-declared-state")
        .unwrap();
    runtime.set_storage(storage);
    let err = runtime
        .spawn_all()
        .await
        .expect_err("storage error must not be absorbed by escalate");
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
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while registry.read().await.find_by_name("worker").is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "worker must start before the crash"
        );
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

// ── #854: direct dispatch refuses saved state it cannot read ─────────────────

const REFUSAL_PROGRAM: &str = r#"states Phase
  waiting -> ready
  ready -> waiting

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  on ping
    seen = "{lifecycle}:{memory.note}"
    say "HANDLER-RAN"
    memory.note = "changed"
    give seen
"#;

const VALID_MEMORY_JSON: &str =
    r#"{"note":{"value":{"Text":"kept"},"confidence":1.0,"source":"Deterministic"}}"#;

fn seed_stored_state(store_path: &Path, memory: Option<&str>, lifecycle: Option<&str>) {
    if let Some(parent) = store_path.parent() {
        std::fs::create_dir_all(parent).expect("create storage root");
    }
    let storage = ForgeStorage::open(store_path).expect("open storage");
    if let Some(memory) = memory {
        storage
            .store("agent:worker:memory", memory)
            .expect("seed memory");
    }
    if let Some(lifecycle) = lifecycle {
        storage
            .store("agent:worker:lifecycle", lifecycle)
            .expect("seed lifecycle");
    }
}

fn stored_agent_state(store_path: &Path) -> (Option<String>, Option<String>) {
    let storage = ForgeStorage::open(store_path).expect("open storage");
    (
        storage.get("agent:worker:memory").expect("read memory"),
        storage
            .get("agent:worker:lifecycle")
            .expect("read lifecycle"),
    )
}

fn assert_refusal_text(text: &str, key: &str, reason: &str, path: &Path) {
    assert!(
        text.contains(&format!("storage error for key '{key}'")),
        "error must name key '{key}': {text}"
    );
    assert!(
        text.contains(reason),
        "error must name reason '{reason}': {text}"
    );
    assert!(
        text.contains("correct the program"),
        "error must say to correct the program: {text}"
    );
    assert!(
        text.contains("move the storage file") && text.contains("every agent"),
        "error must say how to start without saved state and what the file holds: {text}"
    );
    assert!(
        text.contains(&path.display().to_string()),
        "error must name the storage file '{}': {text}",
        path.display()
    );
    assert!(
        !text.contains("--reset"),
        "forge send has no --reset option: {text}"
    );
}

fn assert_refusal_error(err: &RuntimeError, key: &str, reason: &str, path: &Path) {
    assert!(
        matches!(err, RuntimeError::Storage { key: k, .. } if k == key),
        "expected storage error naming '{key}', got {err:?}"
    );
    assert_refusal_text(&err.to_string(), key, reason, path);
}

fn clean_env_command(
    binary: &Path,
    args: &[&str],
    cwd: &Path,
    home: &Path,
    storage_root: &Path,
) -> std::process::Command {
    let root = env!("CARGO_MANIFEST_DIR");
    let mock_config = format!("{root}/tests/fixtures/engineering_team/mock.config.toml");
    let mut cmd = std::process::Command::new(binary);
    cmd.args(args)
        .current_dir(cwd)
        .env("FORGE_CONFIG", &mock_config)
        .env("HOME", home)
        .env("FORGE_MOCK", "1")
        .env("FORGE_STORAGE_ROOT", storage_root)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_HANDLER_TIMEOUT_SECS");
    cmd
}

fn cli_workspace(
    memory: Option<&str>,
    lifecycle: Option<&str>,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let storage_root = dir.path().join("storage");
    let store_path = storage_root.join("store.redb");
    seed_stored_state(&store_path, memory, lifecycle);
    (dir, cwd, home, storage_root, store_path)
}

fn assert_send_refused(
    json: bool,
    memory: Option<&str>,
    lifecycle: Option<&str>,
    key: &str,
    reason: &str,
) {
    let (dir, cwd, home, storage_root, store_path) = cli_workspace(memory, lifecycle);
    let program = dir.path().join("worker.forge");
    std::fs::write(&program, REFUSAL_PROGRAM).unwrap();
    let before = stored_agent_state(&store_path);
    let program_arg = program.to_str().unwrap();
    let args: &[&str] = if json {
        &["send", "--json", program_arg, "ping"]
    } else {
        &["send", program_arg, "ping"]
    };
    let output = clean_env_command(
        Path::new(env!("CARGO_BIN_EXE_forge")),
        args,
        &cwd,
        &home,
        &storage_root,
    )
    .output()
    .expect("run forge send");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if json {
        let doc: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("expected one JSON document ({e}): {stdout}"));
        assert_eq!(doc["status"], "error");
        assert_eq!(doc["command"], "send");
        assert_eq!(doc["error"]["type"], "runtime");
        let message = doc["error"]["message"].as_str().unwrap_or_default();
        assert_refusal_text(message, key, reason, &store_path);
        assert_eq!(doc["data"]["output"], serde_json::json!([]));
        assert!(
            !doc.to_string().contains("HANDLER-RAN"),
            "handler must not run: {doc}"
        );
    } else {
        assert!(
            !stdout.contains("HANDLER-RAN") && !stdout.contains("pong"),
            "handler must not run: {stdout}"
        );
        assert_eq!(
            stderr.matches("error:").count(),
            1,
            "one error line expected: {stderr}"
        );
        assert_refusal_text(&stderr, key, reason, &store_path);
    }
    assert_eq!(
        stored_agent_state(&store_path),
        before,
        "stored bytes must stay unchanged after refusal and process end"
    );
}

fn assert_agent_refused(memory: Option<&str>, lifecycle: Option<&str>, key: &str, reason: &str) {
    let (dir, cwd, home, storage_root, store_path) = cli_workspace(memory, lifecycle);
    let program = dir.path().join("worker.forge");
    std::fs::write(&program, REFUSAL_PROGRAM).unwrap();
    let before = stored_agent_state(&store_path);
    let mut cmd = clean_env_command(
        Path::new(env!("CARGO_BIN_EXE_forge")),
        &["agent", program.to_str().unwrap()],
        &cwd,
        &home,
        &storage_root,
    );
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn forge agent");
    let mut stdin = child.stdin.take().expect("agent stdin");
    stdin
        .write_all(b"ping\nping\nquit\n")
        .expect("write agent stdin");
    drop(stdin);
    let output = child.wait_with_output().expect("wait for forge agent");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("HANDLER-RAN"),
        "handler must not run: {stdout}"
    );
    assert!(stdout.contains("bye!"), "REPL must end normally: {stdout}");
    assert_eq!(
        stdout.matches("> ").count(),
        3,
        "the prompt must go on after each refused event: {stdout}"
    );
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("error: "))
        .collect();
    assert_eq!(
        errors.len(),
        2,
        "each of two events must be refused once: {stderr}"
    );
    assert_eq!(errors[0], errors[1], "same error every dispatch: {stderr}");
    assert_refusal_text(errors[0], key, reason, &store_path);
    assert_eq!(
        stored_agent_state(&store_path),
        before,
        "stored bytes must stay unchanged after refusal and process end"
    );
}

#[tokio::test]
async fn dispatch_refuses_unknown_lifecycle_state_with_same_error_twice() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    storage
        .store("agent:worker:memory", VALID_MEMORY_JSON)
        .unwrap();
    storage
        .store("agent:worker:lifecycle", "not-a-declared-state")
        .unwrap();
    let before = (
        storage.get("agent:worker:memory").unwrap(),
        storage.get("agent:worker:lifecycle").unwrap(),
    );
    let program = parse_program(REFUSAL_PROGRAM);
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
    let first = agent
        .dispatch("ping", HashMap::new())
        .await
        .expect_err("unknown stored lifecycle state must refuse dispatch");
    let second = agent
        .dispatch("ping", HashMap::new())
        .await
        .expect_err("unknown stored lifecycle state must refuse every dispatch");
    assert_eq!(
        first.to_string(),
        second.to_string(),
        "two dispatches in one process must return the same error"
    );
    assert_refusal_error(
        &first,
        "agent:worker:lifecycle",
        "unknown lifecycle state 'not-a-declared-state'",
        &store_path,
    );
    assert!(
        agent.outputs().is_empty(),
        "handler must not run: {:?}",
        agent.outputs()
    );
    drop(agent);
    assert_eq!(
        (
            storage.get("agent:worker:memory").unwrap(),
            storage.get("agent:worker:lifecycle").unwrap(),
        ),
        before,
        "stored bytes must stay unchanged after refusal and process end"
    );
}

#[tokio::test]
async fn dispatch_restores_valid_saved_state() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("store.redb");
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    storage
        .store("agent:worker:memory", VALID_MEMORY_JSON)
        .unwrap();
    storage.store("agent:worker:lifecycle", "ready").unwrap();
    let program = parse_program(REFUSAL_PROGRAM);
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
    let value = agent
        .dispatch("ping", HashMap::new())
        .await
        .expect("valid saved state must dispatch")
        .expect("handler must give a value");
    assert_eq!(format!("{}", value.value), "ready:kept");
    assert!(
        agent.outputs().iter().any(|line| line == "HANDLER-RAN"),
        "handler must run with valid saved state: {:?}",
        agent.outputs()
    );
}

#[test]
fn send_text_refuses_damaged_memory() {
    assert_send_refused(
        false,
        Some("{ not memory json"),
        Some("ready"),
        "agent:worker:memory",
        "line 1 column",
    );
}

#[test]
fn send_json_refuses_damaged_memory() {
    assert_send_refused(
        true,
        Some("{ not memory json"),
        Some("ready"),
        "agent:worker:memory",
        "line 1 column",
    );
}

#[test]
fn agent_repl_refuses_damaged_memory() {
    assert_agent_refused(
        Some("{ not memory json"),
        Some("ready"),
        "agent:worker:memory",
        "line 1 column",
    );
}

#[test]
fn send_text_refuses_unknown_lifecycle_state() {
    assert_send_refused(
        false,
        Some(VALID_MEMORY_JSON),
        Some("not-a-declared-state"),
        "agent:worker:lifecycle",
        "unknown lifecycle state 'not-a-declared-state'",
    );
}

#[test]
fn send_json_refuses_unknown_lifecycle_state() {
    assert_send_refused(
        true,
        Some(VALID_MEMORY_JSON),
        Some("not-a-declared-state"),
        "agent:worker:lifecycle",
        "unknown lifecycle state 'not-a-declared-state'",
    );
}

#[test]
fn agent_repl_refuses_unknown_lifecycle_state() {
    assert_agent_refused(
        Some(VALID_MEMORY_JSON),
        Some("not-a-declared-state"),
        "agent:worker:lifecycle",
        "unknown lifecycle state 'not-a-declared-state'",
    );
}

struct TargetDirGuard {
    old: Option<std::ffi::OsString>,
}

impl TargetDirGuard {
    fn set(path: &Path) -> Self {
        let old = std::env::var_os("CARGO_TARGET_DIR");
        std::env::set_var("CARGO_TARGET_DIR", path);
        Self { old }
    }
}

impl Drop for TargetDirGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var("CARGO_TARGET_DIR", value),
            None => std::env::remove_var("CARGO_TARGET_DIR"),
        }
    }
}

#[test]
fn generated_agent_command_refuses_saved_state_it_cannot_read() {
    use forge::build::BuildPipeline;
    use forge::manifest::ProjectManifest;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(project.join("worker.forge"), REFUSAL_PROGRAM).unwrap();
    std::fs::write(
        project.join("forge.project.toml"),
        r#"[project]
name = "savedstateagent"
version = "0.1.0"

[build]
entry = "worker.forge"
"#,
    )
    .unwrap();
    let manifest =
        ProjectManifest::load(&project.join("forge.project.toml")).expect("load manifest");
    let bin_dir = dir.path().join("bin");
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target_dir).unwrap();
    let _target_guard = TargetDirGuard::set(&target_dir);
    let built = BuildPipeline::new(manifest, project.clone())
        .release(false)
        .output_dir(Some(bin_dir))
        .build()
        .expect("build generated agent binary");

    let cases = [
        (
            "damaged-memory",
            Some("{ not memory json"),
            Some("ready"),
            "agent:worker:memory",
            "line 1 column",
        ),
        (
            "unknown-lifecycle",
            Some(VALID_MEMORY_JSON),
            Some("not-a-declared-state"),
            "agent:worker:lifecycle",
            "unknown lifecycle state 'not-a-declared-state'",
        ),
    ];
    for (label, memory, lifecycle, key, reason) in cases {
        let storage_root = dir.path().join(format!("{label}-storage"));
        let store_path = storage_root.join("store.redb");
        seed_stored_state(&store_path, memory, lifecycle);
        let before = stored_agent_state(&store_path);
        let output = clean_env_command(&built.binary_path, &["ping"], &cwd, &home, &storage_root)
            .output()
            .expect("run generated agent command");
        assert_eq!(
            output.status.code(),
            Some(1),
            "{label}: stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains("HANDLER-RAN") && !stdout.contains("pong"),
            "{label}: handler must not run: {stdout}"
        );
        assert_eq!(
            stderr.matches("error:").count(),
            1,
            "{label}: one error line expected: {stderr}"
        );
        assert_refusal_text(&stderr, key, reason, &store_path);
        assert_eq!(
            stored_agent_state(&store_path),
            before,
            "{label}: stored bytes must stay unchanged after refusal and process end"
        );
    }

    // A storage file that cannot be opened at all stops the command before
    // any handler runs, instead of starting from scratch (#854).
    let damaged_root = dir.path().join("damaged-storage");
    let damaged_path = damaged_root.join("store.redb");
    std::fs::create_dir_all(&damaged_root).unwrap();
    std::fs::write(&damaged_path, b"this is not a redb database").unwrap();
    let damaged_bytes = std::fs::read(&damaged_path).unwrap();
    let output = clean_env_command(&built.binary_path, &["ping"], &cwd, &home, &damaged_root)
        .output()
        .expect("run generated agent command with damaged storage");
    assert_eq!(
        output.status.code(),
        Some(1),
        "damaged storage: stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("HANDLER-RAN"),
        "handler must not run: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to open storage") && stderr.contains("not a redb database"),
        "damaged storage must stop with the open error: {stderr}"
    );
    assert_eq!(
        std::fs::read(&damaged_path).unwrap(),
        damaged_bytes,
        "damaged storage file must stay unchanged"
    );

    // A command for a server does not need the local storage: here it gets as
    // far as the connection, which nothing accepts.
    let output = clean_env_command(
        &built.binary_path,
        &["--server", "http://127.0.0.1:1", "ping"],
        &cwd,
        &home,
        &damaged_root,
    )
    .output()
    .expect("run generated agent command for a server");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("127.0.0.1:1") && !stderr.contains("storage"),
        "the server decides, not the local storage: {stderr}"
    );

    // The same for a file locked by another process holding it open.
    let locked_root = dir.path().join("locked-storage");
    let locked_path = locked_root.join("store.redb");
    seed_stored_state(&locked_path, Some(VALID_MEMORY_JSON), Some("ready"));
    let _holder = ForgeStorage::open(&locked_path).expect("hold storage open");
    let output = clean_env_command(&built.binary_path, &["ping"], &cwd, &home, &locked_root)
        .output()
        .expect("run generated agent command with locked storage");
    assert_eq!(
        output.status.code(),
        Some(1),
        "locked storage: stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("HANDLER-RAN"),
        "handler must not run: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to open storage"),
        "locked storage must stop with the open error: {stderr}"
    );
}

// `forge serve` keeps agent state in `server.redb`; the refusal names that
// file and notes it holds other data of the server (#854).
#[test]
fn server_redb_refusal_names_the_file_and_other_server_data() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("server.redb");
    seed_stored_state(&store_path, Some("{ not memory json"), Some("ready"));
    let storage = Arc::new(ForgeStorage::open(&store_path).unwrap());
    let program = parse_program(REFUSAL_PROGRAM);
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
    let err = validate_stored_agent_state(&storage, &decl, Some(&states))
        .expect_err("damaged memory in server.redb must be refused");
    let text = err.to_string();
    assert!(
        text.contains(&store_path.display().to_string()),
        "error must name the server.redb file: {text}"
    );
    assert!(
        text.contains("also holds other data of the server"),
        "error must note server.redb holds other server data: {text}"
    );
    assert!(
        text.contains("move the storage file") && text.contains("every agent"),
        "error must still say move, not delete, and what the file holds: {text}"
    );
}
