//! Acceptance tests for `retire "<name>"` asking first (#904).
//!
//! `retire "name"` asks the target to finish the handler it is in, deliver its
//! emitted events, save its state and end like a plain `retire`. Only a target
//! that has not ended at the stop limit is cut off. The target is matched by
//! instance alias only: a spawned agent (detached or inline under `fn main`)
//! binds an alias only when `as` gives one, a system agent binds its system
//! binding's alias, and a warden-managed agent has no alias; an agent without
//! an alias is not matched by its declaration name. An agent naming itself
//! retires normally, and a target that cannot be ended is an error that stays
//! registered.

#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge::ast::{AgentDecl, Program, SystemDecl, TopLevel, WardenDecl};
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{
    InstanceRegistry, ProcessState, SharedInstanceRegistry, SharedProcessState,
};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::warded::WardedRuntime;
use forge::tracer::Tracer;

const LIMIT: Duration = Duration::from_secs(12);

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

fn agent_decl(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("source must declare agent '{name}'"))
}

fn warden_decl(program: &Program, name: &str) -> WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("source must declare warden '{name}'"))
}

fn shared_registry() -> SharedInstanceRegistry {
    Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()))
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn write_script(dir: &Path, name: &str, body: &str) -> String {
    let script = dir.join(name);
    std::fs::write(&script, body).expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    script.display().to_string()
}

fn write_gate_script(dir: &Path, name: &str, started: &Path, release: &Path) -> String {
    write_script(
        dir,
        name,
        &format!(
            "#!/bin/sh\nprintf started > {}\nwhile [ ! -e {} ]; do sleep 0.02; done\nexit 0\n",
            shell_quote(started),
            shell_quote(release),
        ),
    )
}

fn write_sleep_script(dir: &Path, name: &str, pid: &Path, started: &Path) -> String {
    write_script(
        dir,
        name,
        &format!(
            "#!/bin/sh\nprintf '%s' $$ > {}\nprintf started > {}\nexec sleep 600\n",
            shell_quote(pid),
            shell_quote(started),
        ),
    )
}

async fn wait_for_file(what: &str, path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn read_pid(path: &Path) -> i32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                return pid;
            }
        }
        assert!(start.elapsed() < LIMIT, "timed out reading pid {path:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// True once the registered instance reaches `expected`; false if it leaves
/// the registry or has already ended before that.
async fn wait_for_status(
    registry: &SharedInstanceRegistry,
    alias: &str,
    expected: ProcessState,
) -> bool {
    let start = Instant::now();
    loop {
        let state = registry
            .read()
            .await
            .find_by_alias(alias)
            .map(|info| info.process_state());
        match state {
            Some(state) if state == expected => return true,
            Some(ProcessState::Ended) | None => return false,
            _ => {}
        }
        assert!(
            start.elapsed() < LIMIT,
            "timed out waiting for {alias} to reach {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn pid_alive(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
}

struct KillPid(i32);

impl Drop for KillPid {
    fn drop(&mut self) {
        let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

async fn wait_pid_gone(pid: i32) {
    let start = Instant::now();
    while pid_alive(pid) {
        assert!(start.elapsed() < LIMIT, "process {pid} did not exit");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn say_logged(tracer: &Tracer, text: &str) -> bool {
    tracer
        .captured_log()
        .iter()
        .any(|(name, v)| name == "say" && v["text"] == text)
}

fn shutdown_reason(tracer: &Tracer, agent: &str) -> Vec<String> {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentShutdown" && v["agent"] == agent)
        .map(|(_, v)| v["reason"].as_str().unwrap_or_default().to_string())
        .collect()
}

async fn spawn_target(
    decl: AgentDecl,
    program: Program,
    storage: Option<Arc<ForgeStorage>>,
    registry: &SharedInstanceRegistry,
    bus: &forge::runtime::event_bus::SharedEventBus,
    tracer: &Tracer,
) -> AgentProcess {
    AgentProcess::new(
        decl,
        None,
        providers(),
        Some(tracer.clone()),
        program,
        storage,
        Some(registry.clone()),
        None,
    )
    .with_identity_token()
    .with_event_bus(bus.clone())
    .await
}

async fn spawn_registered(
    mut process: AgentProcess,
    registry: &SharedInstanceRegistry,
    agent_name: &str,
    alias: &str,
) -> tokio::task::JoinHandle<Result<(), forge::runtime::executor::RuntimeError>> {
    let id = process.identity().instance_id;
    let state = process.process_state();
    registry
        .write()
        .await
        .register_with_id_with_state(id, agent_name, Some(alias), state);
    tokio::spawn(async move { process.run().await })
}

async fn publish_never(bus: &forge::runtime::event_bus::SharedEventBus) {
    bus.read().await.publish(&EventPayload {
        event_name: "Never".to_string(),
        args: vec![],
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_asks_the_target_to_finish_deliver_events_and_save_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let started = dir.path().join("handler.started");
    let release = dir.path().join("handler.release");
    let script = write_gate_script(dir.path(), "gate.sh", &started, &release);
    let source = format!(
        r#"event Never
  n: Number
event Done
  n: Number

agent target
  memory
    note: Text
  subscribe Never
  on Never
    memory.note = "kept"
    emit Done(n: 1)
    r = command ["sh", "{script}"] timeout 30s
    say "handler-done"
"#,
        script = script
    );
    let program = parse_program(&source);
    let decl = agent_decl(&program, "target");
    let registry = shared_registry();
    let bus = EventBus::new_shared(None);
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("storage"));
    let tracer = Tracer::with_capture();
    let target = spawn_target(
        decl,
        program,
        Some(storage.clone()),
        &registry,
        &bus,
        &tracer,
    )
    .await;
    let mut observer = bus.write().await.subscribe("Done", "observer", None);
    let target_task = spawn_registered(target, &registry, "target", "t").await;
    publish_never(&bus).await;
    wait_for_file("target handler to start", &started).await;

    let killer_registry = registry.clone();
    let killer = tokio::spawn(async move {
        TaskExecutor::new(
            parse_program("fn main\n  retire \"t\"\n"),
            providers(),
            None,
        )
        .with_stdout_echo(false)
        .with_instance_registry(killer_registry)
        .run()
        .await
    });
    let saw_stopping = wait_for_status(&registry, "t", ProcessState::Stopping).await;
    std::fs::write(&release, "go").expect("release handler");
    if !saw_stopping {
        target_task.abort();
        let _ = target_task.await;
        panic!("retire must ask the target first instead of cutting it off");
    }

    let killer_result = tokio::time::timeout(LIMIT, killer)
        .await
        .expect("killer run timed out")
        .expect("killer task panicked");
    assert!(
        killer_result.is_ok(),
        "retire run must succeed: {killer_result:?}"
    );
    let target_result = tokio::time::timeout(LIMIT, target_task)
        .await
        .expect("target did not end")
        .expect("target task panicked");
    assert!(
        target_result.is_ok(),
        "target run must succeed: {target_result:?}"
    );

    let event = tokio::time::timeout(Duration::from_secs(5), observer.recv())
        .await
        .expect("emitted event was not delivered")
        .expect("observer channel closed");
    assert_eq!(event.event_name, "Done");
    assert!(
        say_logged(&tracer, "handler-done"),
        "the target handler did not finish: {:?}",
        tracer.captured_log()
    );
    let memory = storage
        .get("agent:target:memory")
        .expect("read memory")
        .expect("memory was not saved");
    assert!(
        memory.contains("kept"),
        "retire must save the target's state: {memory}"
    );
    assert_eq!(
        shutdown_reason(&tracer, "target"),
        vec!["retire"],
        "the target must end like a plain retire"
    );
    assert!(
        registry.read().await.find_by_alias("t").is_none(),
        "retire must remove the ended target's entry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_cuts_off_a_target_that_has_not_ended_at_the_stop_limit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let pid_file = dir.path().join("pid");
    let started = dir.path().join("started");
    let script = write_sleep_script(dir.path(), "sleep.sh", &pid_file, &started);
    let source = format!(
        r#"event Never
  n: Number

agent target
  subscribe Never
  on Never
    r = command ["sh", "{script}"] timeout 30s
    say "handler-done"
"#,
        script = script
    );
    let program = parse_program(&source);
    let decl = agent_decl(&program, "target");
    let registry = shared_registry();
    let bus = EventBus::new_shared(None);
    let tracer = Tracer::with_capture();
    let target = spawn_target(decl, program, None, &registry, &bus, &tracer).await;
    let target_task = spawn_registered(target, &registry, "target", "t").await;
    publish_never(&bus).await;
    wait_for_file("target handler to start", &started).await;
    let pid = read_pid(&pid_file).await;
    let _kill_guard = KillPid(pid);

    let start = Instant::now();
    let killer_registry = registry.clone();
    let killer_result = tokio::time::timeout(
        LIMIT,
        TaskExecutor::new(
            parse_program("fn main\n  retire \"t\"\n"),
            providers(),
            None,
        )
        .with_stdout_echo(false)
        .with_instance_registry(killer_registry)
        .run(),
    )
    .await
    .expect("retire run timed out");
    let elapsed = start.elapsed();
    assert!(
        killer_result.is_ok(),
        "the cut-off retire must succeed: {killer_result:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(2500),
        "the target must be asked for the whole stop limit before it is cut off ({elapsed:?})"
    );
    let target_result = tokio::time::timeout(Duration::from_secs(3), target_task)
        .await
        .expect("the target was not cut off")
        .expect("target task panicked");
    assert!(
        target_result.is_ok(),
        "cut-off target run failed: {target_result:?}"
    );
    assert!(
        !say_logged(&tracer, "handler-done"),
        "a cut-off handler must not finish"
    );
    assert_eq!(
        shutdown_reason(&tracer, "target"),
        vec!["aborted"],
        "the target must be cut off at the stop limit"
    );
    assert!(
        registry.read().await.find_by_alias("t").is_none(),
        "retire must remove the ended target's entry"
    );
    wait_pid_gone(pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_naming_itself_retires_normally() {
    let source = r#"agent self_retiring
  on start
    say "before-retire"
    retire "me"

fn main
  spawn self_retiring as "me"
"#;
    let registry = shared_registry();
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(parse_program(source), providers(), Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone());
    let start = Instant::now();
    let result = tokio::time::timeout(LIMIT, executor.run())
        .await
        .expect("self retire run timed out");
    assert!(result.is_ok(), "self retire must succeed: {result:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "naming itself must not wait for a stop limit"
    );
    assert!(say_logged(&tracer, "before-retire"));
    assert_eq!(shutdown_reason(&tracer, "self_retiring"), vec!["retire"]);
    let info = registry
        .read()
        .await
        .find_by_alias("me")
        .expect("a normal retire keeps the ended entry");
    assert_eq!(info.process_state(), ProcessState::Ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_works_for_an_agent_spawned_inline_under_fn_main() {
    let dir = tempfile::tempdir().expect("temp dir");
    let started = dir.path().join("target.started");
    let release = dir.path().join("target.release");
    let script = write_gate_script(dir.path(), "gate.sh", &started, &release);
    let source = format!(
        r#"event Never
  n: Number

agent inline_target
  subscribe Never
  on start
    spawn killer as "killer"
    r = command ["sh", "{script}"] timeout 30s
    say "target-handler-done"
  on Never
    say "never"

agent killer
  on start
    retire "inline-target"

fn main
  spawn inline_target as "inline-target"
"#,
        script = script
    );
    let registry = shared_registry();
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(parse_program(&source), providers(), Some(tracer.clone()))
        .with_stdout_echo(false)
        .with_instance_registry(registry.clone());
    let run_registry = registry.clone();
    let run_task = tokio::spawn(async move { executor.run().await });
    wait_for_file("inline target handler to start", &started).await;
    let saw_stopping = wait_for_status(&registry, "inline-target", ProcessState::Stopping).await;
    std::fs::write(&release, "go").expect("release handler");
    if !saw_stopping {
        run_task.abort();
        let _ = run_task.await;
        panic!("retire must ask an inline target first");
    }
    let result = tokio::time::timeout(LIMIT, run_task)
        .await
        .expect("inline target run did not finish")
        .expect("run task panicked");
    assert!(result.is_ok(), "retire run must succeed: {result:?}");
    assert!(say_logged(&tracer, "target-handler-done"));
    assert_eq!(shutdown_reason(&tracer, "inline_target"), vec!["retire"]);
    assert!(
        run_registry
            .read()
            .await
            .find_by_alias("inline-target")
            .is_none(),
        "retire must remove the inline target's entry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_works_for_a_system_started_agent() {
    let dir = tempfile::tempdir().expect("temp dir");
    let started = dir.path().join("started");
    let source = format!(
        r#"event Never
  n: Number

agent target
  subscribe Never
  on start
    r = command ["sh", "-c", "printf started > '{started}'"] timeout 10s
    say "target-started"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s '{started}' ]; do sleep 0.02; done"] timeout 10s
    retire "t"

system demo
  use
    t: target
    k: killer
"#,
        started = started.display()
    );
    let (system_decl, program) = parse_system(&source);
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers(),
        Some(tracer.clone()),
        None,
    )
    .expect("system builds");
    let result = tokio::time::timeout(Duration::from_secs(8), runtime.start())
        .await
        .expect("system did not exit after retire");
    assert!(result.is_ok(), "system run must succeed: {result:?}");
    assert!(say_logged(&tracer, "target-started"));
    assert_eq!(shutdown_reason(&tracer, "target"), vec!["retire"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_does_not_match_a_declaration_name_for_a_warden_managed_agent() {
    let dir = tempfile::tempdir().expect("temp dir");
    let started = dir.path().join("worker.started");
    let release = dir.path().join("worker.release");
    let source = format!(
        r#"event Never
  n: Number

agent worker
  subscribe Never
  on start
    r = command ["sh", "-c", "printf started > {started}; while [ ! -e {release} ]; do sleep 0.02; done"] timeout 30s
    say "worker-done"
    retire

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -e {started} ]; do sleep 0.02; done"] timeout 30s
    retire "worker"

warden boss
  manages [worker, killer]
"#,
        started = shell_quote(&started),
        release = shell_quote(&release),
    );
    let program = parse_program(&source);
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(
        warden_decl(&program, "boss"),
        &program,
        providers(),
        Some(tracer.clone()),
    );
    runtime.spawn_all().await.expect("spawn managed agents");
    let registry = runtime.instance_registry().clone();
    let run = tokio::spawn(async move { runtime.run().await });

    let start = Instant::now();
    while shutdown_reason(&tracer, "killer").is_empty() {
        assert!(
            start.elapsed() < LIMIT,
            "the killer did not end after its retire statement"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(shutdown_reason(&tracer, "killer"), vec!["retire"]);
    assert!(
        !say_logged(&tracer, "worker-done"),
        "the warden-managed worker must still be in its handler, not retired by declaration name"
    );
    assert_eq!(
        registry.read().await.find_by_name("worker").len(),
        1,
        "retire must not match a warden-managed agent by its declaration name"
    );

    std::fs::write(&release, "go").expect("release the worker handler");
    let result = tokio::time::timeout(LIMIT, run)
        .await
        .expect("warden did not end after the worker retired")
        .expect("warden task panicked");
    assert!(result.is_ok(), "warden run must succeed: {result:?}");
    assert!(say_logged(&tracer, "worker-done"));
    assert_eq!(shutdown_reason(&tracer, "worker"), vec!["retire"]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_agents_retiring_each_other_both_end() {
    let dir = tempfile::tempdir().expect("temp dir");
    let alpha_ready = dir.path().join("alpha.ready");
    let beta_ready = dir.path().join("beta.ready");
    let source = format!(
        r#"event Never
  n: Number

agent alpha
  subscribe Never
  on start
    say "alpha-before"
    g = command ["sh", "-c", "printf r > '{alpha_ready}'; while [ ! -e '{beta_ready}' ]; do sleep 0.02; done"] timeout 30s
    retire "y"

agent beta
  subscribe Never
  on start
    say "beta-before"
    g = command ["sh", "-c", "printf r > '{beta_ready}'; while [ ! -e '{alpha_ready}' ]; do sleep 0.02; done"] timeout 30s
    retire "x"

system mutual
  use
    x: alpha
    y: beta
"#,
        alpha_ready = alpha_ready.display(),
        beta_ready = beta_ready.display(),
    );
    let (system_decl, program) = parse_system(&source);
    let tracer = Tracer::with_capture();
    let runtime = SystemRuntime::new(
        &system_decl,
        &program,
        providers(),
        Some(tracer.clone()),
        None,
    )
    .expect("system builds");
    let start = Instant::now();
    let result = tokio::time::timeout(LIMIT, runtime.start())
        .await
        .expect("mutual retire did not end");
    let elapsed = start.elapsed();
    assert!(result.is_ok(), "mutual retire run must succeed: {result:?}");
    assert!(elapsed >= Duration::from_millis(2500));
    assert!(say_logged(&tracer, "alpha-before"));
    assert!(say_logged(&tracer, "beta-before"));
    let alpha = shutdown_reason(&tracer, "alpha");
    let beta = shutdown_reason(&tracer, "beta");
    assert_eq!(alpha.len(), 1, "alpha shutdown reasons: {alpha:?}");
    assert_eq!(beta.len(), 1, "beta shutdown reasons: {beta:?}");
    assert!(
        alpha
            .iter()
            .chain(beta.iter())
            .all(|reason| reason == "retire" || reason == "aborted"),
        "both routes end like a retire or are cut off: alpha={alpha:?} beta={beta:?}"
    );
    assert!(
        alpha
            .iter()
            .chain(beta.iter())
            .any(|reason| reason == "aborted"),
        "at least one blocked target must be cut off at the stop limit: alpha={alpha:?} beta={beta:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_cannot_end_is_an_error_and_stays_registered() {
    let registry = shared_registry();
    let id = uuid::Uuid::new_v4();
    registry.write().await.register_with_id_with_state(
        id,
        "stuck",
        Some("stuck"),
        SharedProcessState::running(),
    );
    let executor = TaskExecutor::new(
        parse_program("fn main\n  retire \"stuck\"\n"),
        providers(),
        None,
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone());
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(15), executor.run())
        .await
        .expect("retire of an unendable agent did not return");
    let elapsed = start.elapsed();
    let error = result.expect_err("an unendable target must be an error");
    let text = format!("{error}");
    assert!(
        text.contains("stuck"),
        "the error must name the target: {text}"
    );
    assert!(
        elapsed >= Duration::from_millis(5500),
        "the target must get the stop limit before and after the cut off ({elapsed:?})"
    );
    let info = registry
        .read()
        .await
        .find_by_alias("stuck")
        .expect("an unendable target must stay registered");
    assert_ne!(
        info.process_state(),
        ProcessState::Ended,
        "the target never ended"
    );
}
