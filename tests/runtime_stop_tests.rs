// Scripted tests for the runtime stop (#643 slice 1). No signals, no fixed
// sleep as proof; timeouts only detect a hang. The process-wide session stop
// is never called here: session tests live in session_manager with own lists.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{Program, SystemDecl, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentProcess, AgentSignal};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::clock::Clock;
use forge::runtime::command_manager::CommandManager;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::{
    stop_program_work, ProgramOwner, ProgramStop, RunFuture, RuntimeError, TaskExecutor,
};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::task_owner::{Admission, RunOwner};
use forge::runtime::warded::{SharedWardenSnapshots, WardenSnapshot};
use forge::tracer::Tracer;
use tokio::sync::mpsc;

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn system_decl(program: &Program) -> SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

fn empty_registry() -> SharedInstanceRegistry {
    Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()))
}

fn system_stop(runtime: &SystemRuntime) -> ProgramStop {
    ProgramStop {
        owners: vec![ProgramOwner {
            owner: runtime.run_owner().clone(),
            registry: runtime.instance_registry().clone(),
            bus: Some(runtime.event_bus().clone()),
        }],
        system: Some(runtime.shutdown_handle()),
        ..ProgramStop::default()
    }
}

enum Probe {
    Never,
    Reply,
}

struct ProbeProvider {
    inner: MockProvider,
    events: mpsc::UnboundedSender<String>,
    rules: Vec<(&'static str, Probe)>,
}

impl ProbeProvider {
    fn providers(
        rules: Vec<(&'static str, Probe)>,
        cost: Option<(f32, f32)>,
    ) -> (Arc<ProviderRegistry>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = MockProvider::new("mock").with_default("mock reply");
        if let Some((input, output)) = cost {
            inner = inner.with_cost(Some(input), Some(output));
        }
        let mut registry = ProviderRegistry::new("mock");
        registry.register(
            "mock",
            Arc::new(Self {
                inner,
                events: tx,
                rules,
            }),
        );
        (Arc::new(registry), rx)
    }
}

#[async_trait]
impl LLMProvider for ProbeProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let prompt = req.prompt.clone();
        for (needle, probe) in &self.rules {
            if prompt.contains(needle) {
                let _ = self.events.send((*needle).to_string());
                match probe {
                    Probe::Never => std::future::pending::<()>().await,
                    Probe::Reply => {}
                }
                break;
            }
        }
        self.inner.complete(req).await
    }
}

async fn wait_for_text(path: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("file was not written in time")
}

async fn wait_for_event(rx: &mut mpsc::UnboundedReceiver<String>, want: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(label) if label == want => return,
                Some(_) => {}
                None => panic!("event channel closed before {want:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {want:?}"));
}

macro_rules! wait_until {
    ($cond:expr) => {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !$cond {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("condition not reached in time")
    };
}

#[cfg(unix)]
async fn wait_process_gone(pid: i32) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("process {pid} still running after stop"));
}

// ── fn main ──────────────────────────────────────────────────────────────────

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_a_long_command_in_fn_main() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let src = format!(
        "fn main\n  c = command \"echo $$ > {}; sleep 60\"\n  say \"never\"\n",
        pid_file.display()
    );
    let owner = RunOwner::new();
    let registry = empty_registry();
    let cmd_mgr = Arc::new(Mutex::new(CommandManager::new()));
    let (executor, stop) = TaskExecutor::new(parse_program(&src), mock_providers(), None)
        .with_stdout_echo(false)
        .with_run_owner(owner.clone())
        .with_instance_registry(registry.clone())
        .with_command_manager(cmd_mgr)
        .prepare_run();
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = executor.run().await;
        Ok(())
    }));

    let pid = tokio::select! {
        biased;
        _ = run.as_mut().unwrap() => panic!("fn main ended before the stop"),
        pid = async { wait_for_text(&pid_file).await.parse::<i32>().expect("pid") } => pid,
    };
    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the stop must end cleanly within its limit");
    wait_process_gone(pid).await;
    assert!(run.is_none(), "the run future must have been consumed");
}

#[tokio::test]
async fn stop_is_harmless_before_begin_twice_and_after_end() {
    let src = "fn main\n  say \"done\"\n";
    let owner = RunOwner::new();
    let registry = empty_registry();
    let (executor, stop) = TaskExecutor::new(parse_program(src), mock_providers(), None)
        .with_stdout_echo(false)
        .with_run_owner(owner.clone())
        .with_instance_registry(registry.clone())
        .with_command_manager(Arc::new(Mutex::new(CommandManager::new())))
        .prepare_run();
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = executor.run().await;
        Ok(())
    }));
    assert!(stop_program_work(&stop, Duration::from_secs(5), &mut run).await);
    assert!(stop_program_work(&stop, Duration::from_secs(5), &mut run).await);
    assert_eq!(owner.admission(), Admission::Stopped);
    assert_eq!(owner.running(), 0);

    let owner = RunOwner::new();
    let registry = empty_registry();
    let (executor, stop) = TaskExecutor::new(parse_program(src), mock_providers(), None)
        .with_stdout_echo(false)
        .with_run_owner(owner.clone())
        .with_instance_registry(registry.clone())
        .with_command_manager(Arc::new(Mutex::new(CommandManager::new())))
        .prepare_run();
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = executor.run().await;
        Ok(())
    }));
    let _ = run.as_mut().unwrap().await;
    assert!(stop_program_work(&stop, Duration::from_secs(5), &mut run).await);
    assert!(stop_program_work(&stop, Duration::from_secs(5), &mut run).await);
}

// ── AgentProcess ─────────────────────────────────────────────────────────────

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_background_command_stops_and_output_and_cost_stay_readable() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let src = format!(
        r#"use
  llm.reason

agent worker
  on Ping
    result = reason "probe"
    h = command "echo $$ > {}; sleep 60" background true
    say "bg-started"
"#,
        pid_file.display()
    );
    let program = parse_program(&src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let (providers, _events) =
        ProbeProvider::providers(vec![("probe", Probe::Reply)], Some((2.0, 2.0)));
    let tracker = CostTracker::new(None, 100);
    let agent = AgentProcess::new(decl, None, providers, None, program, None, None, None)
        .with_cost_tracker_opt(Some(tracker.clone()));
    agent
        .dispatch("Ping", HashMap::new())
        .await
        .expect("dispatch");
    let pid = wait_for_text(&pid_file).await.parse::<i32>().expect("pid");

    let stop = agent.stop_handle();
    let mut run = None;
    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the agent stop must end cleanly");
    wait_process_gone(pid).await;
    assert!(
        agent.outputs().iter().any(|line| line == "bg-started"),
        "output must stay readable after the stop"
    );
    assert!(
        tracker.summary().total_cost_usd > 0.0,
        "cost must stay readable after the stop"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_spawned_after_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let marker = dir.path().join("spawned");
    let src = format!(
        r#"agent worker
  on Ping
    h = command "echo $$ > {}; sleep 60" background true
    say "started"
  on Again
    h = command "echo spawned > {}" background true
    say "second"
"#,
        pid_file.display(),
        marker.display()
    );
    let program = parse_program(&src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let agent = AgentProcess::new(
        decl,
        None,
        mock_providers(),
        None,
        program,
        None,
        None,
        None,
    );
    agent
        .dispatch("Ping", HashMap::new())
        .await
        .expect("dispatch");
    let pid = wait_for_text(&pid_file).await.parse::<i32>().expect("pid");
    let stop = agent.stop_handle();
    let mut run = None;
    assert!(stop_program_work(&stop, Duration::from_secs(10), &mut run).await);
    wait_process_gone(pid).await;

    let owner = stop.owners[0].owner.clone();
    assert!(owner.try_spawn(async {}).is_none(), "no new task admitted");
    let result = agent.dispatch("Again", HashMap::new()).await;
    let err = result.expect_err("a background command after stop must be refused");
    assert!(err.to_string().contains("run stopped"), "{err}");
    assert!(!marker.exists(), "nothing may be spawned after the stop");
}

#[tokio::test]
async fn dropped_start_gate_never_opens_on_start() {
    let src = r#"use
  llm.reason

agent first
  on start
    result = reason "first on start"
    say result
"#;
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("agent declaration");
    let (providers, mut events) =
        ProbeProvider::providers(vec![("first on start", Probe::Reply)], None);
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let mut agent = AgentProcess::new(decl, None, providers, None, program, None, None, None)
        .with_start_gate(gate_rx);
    drop(gate_tx);

    let result = agent.run().await;
    assert!(
        matches!(result, Err(RuntimeError::FlowError(ref message)) if message == "spawn refused: the run is stopping"),
        "expected the stopped-run refusal, got {result:?}"
    );
    assert!(
        events.try_recv().is_err(),
        "a dropped start gate must never run on start"
    );
}

// ── SystemRuntime ────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_a_busy_agent_in_a_system() {
    let src = r#"use
  llm.reason

event Go
  n: Number

agent worker
  subscribe Go
  on Go(n: Number)
    result = reason "busy call"
    say result

system busy
  use
    w: worker
"#;
    let (providers, mut events) = ProbeProvider::providers(vec![("busy call", Probe::Never)], None);
    let program = parse_program(src);
    let runtime =
        SystemRuntime::new(&system_decl(&program), &program, providers, None, None).unwrap();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "stopped system returned {result:?}");
        Ok(())
    }));

    wait_until!(bus.read().await.subscriber_count("Go") > 0);
    let mut fields = HashMap::new();
    fields.insert(
        "n".to_string(),
        forge::runtime::confidence::ConfidentValue::deterministic(
            forge::runtime::confidence::Value::Number(1.0),
        ),
    );
    bus.read()
        .await
        .publish(&forge::runtime::event_bus::EventPayload {
            event_name: "Go".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields,
        });
    wait_for_event(&mut events, "busy call").await;

    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the system stop must end cleanly");
    assert_eq!(owner.running(), 0);
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_joins_a_warden_in_the_middle_of_a_restart() {
    let src = r#"use
  llm.reason

event Kick
  n: Number

agent worker
  subscribe Kick
  on start
    result = reason "worker boot"
    say result
  on Kick(n: Number)
    requires n < 0 on fail: crash
    say "alive"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 60s then escalate

system restarted
  use
    w: worker
"#;
    let (providers, mut events) =
        ProbeProvider::providers(vec![("worker boot", Probe::Reply)], None);
    let program = parse_program(src);
    let runtime =
        SystemRuntime::new(&system_decl(&program), &program, providers, None, None).unwrap();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let senders = runtime.collect_signal_senders();
    let worker_tx = senders
        .read()
        .await
        .get("worker")
        .cloned()
        .expect("worker signal sender");
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    let run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "stopped system returned {result:?}");
        Ok(())
    }));
    wait_for_event(&mut events, "worker boot").await;
    wait_until!(
        registry.read().await.find_by_name("worker").len() == 1
            && bus.read().await.subscriber_count("Kick") == 1
    );

    let bus_guard = bus.write().await;
    worker_tx
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .expect("worker signal sent");
    wait_until!(registry.read().await.find_by_name("worker").is_empty());

    let stop_for_task = stop.clone();
    let stop_task = tokio::spawn(async move {
        let mut run = run;
        stop_program_work(&stop_for_task, Duration::from_secs(10), &mut run).await
    });
    wait_until!(owner.is_stopped());
    drop(bus_guard);

    let clean = tokio::time::timeout(Duration::from_secs(10), stop_task)
        .await
        .expect("stop task returned")
        .expect("stop task join");
    assert!(clean, "the mid-restart stop must end cleanly");
    assert_eq!(owner.running(), 0);
    assert!(registry.read().await.find_all().is_empty());
    assert!(
        events.try_recv().is_err(),
        "the restart must not spawn a worker after the stop"
    );
}

#[derive(Clone)]
struct TestClock(Arc<AtomicUsize>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn set(&self, ms: u64) {
        self.0.store(ms as usize, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
}

#[tokio::test(start_paused = true)]
async fn stop_joins_a_wake_service_with_a_due_schedule() {
    let src = r#"use
  llm.reason

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: spawn
    emit: Beat
  subscribe Beat
  on start
    result = reason "worker boot"
    say result
  on Beat(n: Number)
    say "beat"

system scheduled
  use
    w: worker
"#;
    let (providers, mut events) =
        ProbeProvider::providers(vec![("worker boot", Probe::Reply)], None);
    let tracer = Tracer::with_capture();
    let clock = TestClock::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
    let program = parse_program(src);
    let runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap()
    .with_shared_storage(storage)
    .with_clock(Arc::new(clock.clone()));
    let owner = runtime.run_owner().clone();
    let bus = runtime.event_bus().clone();
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "stopped system returned {result:?}");
        Ok(())
    }));
    wait_for_event(&mut events, "worker boot").await;

    let fired = |tracer: &Tracer| {
        tracer
            .captured_log()
            .iter()
            .filter(|(name, _)| name == "schedule_fired")
            .count()
    };
    clock.set(2_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    wait_until!(fired(&tracer) > 0);
    let before_stop = fired(&tracer);

    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the wake service stop must end cleanly");
    assert_eq!(owner.running(), 0);
    assert_eq!(bus.read().await.subscriber_count("Beat"), 0);

    for cycle in 1..=3 {
        clock.set(2_000 + cycle * 2_000);
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            fired(&tracer),
            before_stop,
            "a stopped wake service must not fire again (cycle {cycle})"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_partial_start_runs_partial_stop_without_opening_the_gate() {
    let src = r#"use
  llm.reason

agent first
  on start
    result = reason "first on start"
    say result

agent second
  on start
    result = reason "second on start"
    say result

system partial
  use
    f: first
    s: second
"#;
    let (providers, mut events) = ProbeProvider::providers(
        vec![
            ("first on start", Probe::Reply),
            ("second on start", Probe::Reply),
        ],
        None,
    );
    let program = parse_program(src);
    let registry = empty_registry();
    let bus = EventBus::new_shared(None);
    let runtime = SystemRuntime::new(&system_decl(&program), &program, providers, None, None)
        .unwrap()
        .with_shared_infrastructure(bus.clone(), registry.clone());
    let owner = runtime.run_owner().clone();
    let stop = system_stop(&runtime);
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = runtime.start().await;
        Ok(())
    }));

    let guard = registry.write().await;
    tokio::select! {
        biased;
        _ = run.as_mut().unwrap() => panic!("system finished during partial start"),
        _ = std::future::ready(()) => {}
    }
    let run = run.take();
    let stop_for_task = stop.clone();
    let stop_task = tokio::spawn(async move {
        let mut run = run;
        stop_program_work(&stop_for_task, Duration::from_secs(10), &mut run).await
    });
    wait_until!(owner.is_stopped());
    drop(guard);

    let clean = tokio::time::timeout(Duration::from_secs(10), stop_task)
        .await
        .expect("stop task returned")
        .expect("stop task join");
    assert!(clean, "the partial start stop must end cleanly");
    assert_eq!(owner.running(), 0);
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
    assert!(
        events.try_recv().is_err(),
        "a partial start stop must never run on start"
    );
}

// ── Spawned grandchild ───────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_reaches_a_spawned_grandchild() {
    let src = r#"use
  llm.reason

event Start
  n: Number

event Next
  n: Number

agent grandchild
  on start
    result = reason "grandchild probe"
    say result

agent child
  subscribe Next
  on Next(n: Number)
    spawn grandchild as "g"

agent parent
  subscribe Start
  on Start(n: Number)
    spawn child as "c"

system tree
  use
    p: parent
"#;
    let (providers, mut events) =
        ProbeProvider::providers(vec![("grandchild probe", Probe::Never)], None);
    let program = parse_program(src);
    let runtime =
        SystemRuntime::new(&system_decl(&program), &program, providers, None, None).unwrap();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "stopped system returned {result:?}");
        Ok(())
    }));

    let publish = |event: &'static str| {
        let bus = bus.clone();
        async move {
            let mut fields = HashMap::new();
            fields.insert(
                "n".to_string(),
                forge::runtime::confidence::ConfidentValue::deterministic(
                    forge::runtime::confidence::Value::Number(1.0),
                ),
            );
            bus.read()
                .await
                .publish(&forge::runtime::event_bus::EventPayload {
                    event_name: event.to_string(),
                    args: Vec::new(),
                    source_agent: "test".to_string(),
                    fields,
                })
        }
    };
    wait_until!(bus.read().await.subscriber_count("Start") > 0);
    publish("Start").await;
    wait_until!(bus.read().await.subscriber_count("Next") > 0);
    publish("Next").await;
    wait_for_event(&mut events, "grandchild probe").await;

    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the tree stop must end cleanly");
    assert_eq!(owner.running(), 0);
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
}

// ── Correction 1 (#643, PR #816) ─────────────────────────────────────────────

fn fired_count(tracer: &Tracer) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, _)| name == "schedule_fired")
        .count()
}

#[tokio::test(start_paused = true)]
async fn aborted_system_future_is_not_clean_and_nothing_keeps_running() {
    let src = r#"use
  llm.reason

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: spawn
    emit: Beat
  subscribe Beat
  on start
    result = reason "worker boot"
    say result
  on beat()
    say "beat"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 60s then escalate

system scheduled
  use
    w: worker
"#;
    let (providers, mut events) =
        ProbeProvider::providers(vec![("worker boot", Probe::Reply)], None);
    let tracer = Tracer::with_capture();
    let clock = TestClock::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
    let program = parse_program(src);
    let runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap()
    .with_shared_storage(storage)
    .with_clock(Arc::new(clock.clone()));
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    wait_for_event(&mut events, "worker boot").await;
    clock.set(2_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
        if fired_count(&tracer) > 0 {
            break;
        }
    }
    assert!(fired_count(&tracer) > 0, "the schedule must fire");
    let before_stop = fired_count(&tracer);

    // Hold the bus write lock so the next sweep blocks in its bus read; an
    // aborted system future must abort that wake task, not leave it detached.
    let mut bus_guard = bus.write().await;
    let mut late_events = bus_guard.subscribe("beat", "late-observer", None);
    clock.set(4_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
        if fired_count(&tracer) > before_stop {
            break;
        }
    }
    assert!(
        fired_count(&tracer) > before_stop,
        "the second schedule must fire into the blocked dispatch"
    );

    system.abort();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    drop(bus_guard);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(
        late_events.try_recv().is_err(),
        "the aborted system future's wake service must not stay behind detached"
    );
    drop(late_events);
    let mut run: Option<RunFuture<'static>> =
        Some(Box::pin(async move { system.await.map(|_| ()) }));
    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(!clean, "an aborted system future must not be a clean stop");
    let after_stop = fired_count(&tracer);
    assert_eq!(owner.running(), 0);
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
    assert_eq!(bus.read().await.subscriber_count("Beat"), 0);

    clock.set(4_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        fired_count(&tracer),
        after_stop,
        "warden loops and the wake service must not stay behind after an aborted system future"
    );
}

#[tokio::test]
async fn request_before_start_terminates_a_shared_lifecycle() {
    let src = r#"agent worker
  on start
    say "must not start"

system early
  use
    w: worker
"#;
    let program = parse_program(src);
    let mut runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        mock_providers(),
        None,
        None,
    )
    .unwrap();
    let lifecycle = runtime.ensure_lifecycle();
    let owner = runtime.run_owner().clone();
    let stop = system_stop(&runtime);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    stop.system.as_ref().unwrap().request_stop(deadline);

    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        runtime
            .start()
            .await
            .expect("start after request must return Ok");
        Ok(())
    }));
    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "a request before start must stop cleanly");
    assert!(
        lifecycle.is_terminated(),
        "the shared lifecycle must be terminated before start"
    );
    assert!(owner.is_stopped());
    assert_eq!(owner.running(), 0);
    assert!(stop.owners[0].registry.read().await.find_all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_of_fn_main_stops_through_the_prepared_default_executor() {
    let src = r#"use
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
    let (providers, mut events) =
        ProbeProvider::providers(vec![("worker probe", Probe::Never)], None);
    let (executor, stop) = TaskExecutor::new(parse_program(src), providers, None)
        .with_stdout_echo(false)
        .prepare_run();
    let stop_owner = stop
        .owners
        .first()
        .cloned()
        .expect("prepared stop has an owner");
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = executor.run().await;
        Ok(())
    }));
    tokio::select! {
        biased;
        result = run.as_mut().unwrap() => panic!("fn main run ended before the stop: {result:?}"),
        _ = wait_for_event(&mut events, "worker probe") => {}
    }

    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "the detached child must stop cleanly");
    assert_eq!(stop_owner.owner.running(), 0);
    assert!(stop_owner.owner.owned_instances().is_empty());
    assert!(stop_owner.registry.read().await.find_all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_stops_through_task_executor_stop_handle() {
    let src = r#"use
  llm.reason

event Go
  n: Number

agent worker
  subscribe Go
  on Go(n: Number)
    result = reason "busy call"
    say result

system busy
  use
    w: worker
"#;
    let (providers, mut events) = ProbeProvider::providers(vec![("busy call", Probe::Never)], None);
    let (executor, stop) = TaskExecutor::new(parse_program(src), providers, None)
        .with_stdout_echo(false)
        .prepare_run();
    assert!(
        stop.system.is_some(),
        "prepare_run must carry the system shutdown request"
    );
    let stop_owner = stop
        .owners
        .first()
        .cloned()
        .expect("prepared stop has an owner");
    let bus = stop_owner.bus.clone().expect("prepared stop has a bus");
    let run_task = tokio::spawn(async move { executor.run().await });
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let joined = run_task.await.expect("run task join");
        assert!(joined.is_ok(), "system run returned {joined:?}");
        Ok(())
    }));

    wait_until!(bus.read().await.subscriber_count("Go") > 0);
    let mut fields = HashMap::new();
    fields.insert(
        "n".to_string(),
        forge::runtime::confidence::ConfidentValue::deterministic(
            forge::runtime::confidence::Value::Number(1.0),
        ),
    );
    bus.read()
        .await
        .publish(&forge::runtime::event_bus::EventPayload {
            event_name: "Go".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields,
        });
    wait_for_event(&mut events, "busy call").await;
    assert!(
        !stop_owner.owner.owned_instances().is_empty(),
        "the system agent must be owned by the prepared owner"
    );

    let clean = stop_program_work(&stop, Duration::from_secs(10), &mut run).await;
    assert!(clean, "a system through TaskExecutor must stop cleanly");
    assert_eq!(stop_owner.owner.running(), 0);
    assert!(stop_owner.owner.owned_instances().is_empty());
    assert!(stop_owner.registry.read().await.find_all().is_empty());
}

#[tokio::test(start_paused = true)]
async fn request_during_wake_drain_uses_the_requested_deadline() {
    let src = r#"use
  llm.reason

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: spawn
    emit: Beat
  on start
    result = reason "worker boot"
    say result

system scheduled
  use
    w: worker
"#;
    let (providers, mut events) =
        ProbeProvider::providers(vec![("worker boot", Probe::Reply)], None);
    let tracer = Tracer::with_capture();
    let clock = TestClock::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
    let program = parse_program(src);
    let mut runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        providers,
        Some(tracer.clone()),
        None,
    )
    .unwrap()
    .with_shared_storage(storage)
    .with_clock(Arc::new(clock.clone()));
    let lifecycle = runtime.ensure_lifecycle();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let bus = runtime.event_bus().clone();
    let stop = system_stop(&runtime);
    let release = Arc::new(tokio::sync::Notify::new());
    let release_for_task = release.clone();
    let _held = owner
        .spawn_cleanup(async move { release_for_task.notified().await })
        .expect("cleanup admitted");
    let system = tokio::spawn(async move { runtime.start().await });
    wait_for_event(&mut events, "worker boot").await;

    // Hold the bus write lock so the wake sweep blocks in its bus read.
    let bus_guard = bus.write().await;
    clock.set(2_000);
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
        if fired_count(&tracer) > 0 {
            break;
        }
    }
    assert!(
        fired_count(&tracer) > 0,
        "the schedule must fire into the blocked dispatch"
    );

    // Expire the cleanup deadline so the monitor reaches drain_wake_service
    // while the wake join is still blocked on the bus lock.
    tokio::time::advance(Duration::from_secs(5)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(
        !system.is_finished(),
        "the system must be in the wake drain"
    );
    assert!(
        !lifecycle.is_terminated(),
        "a normal drain leaves the lifecycle open"
    );

    release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
    stop.system.as_ref().unwrap().request_stop(deadline);
    for _ in 0..200 {
        tokio::task::yield_now().await;
        if lifecycle.is_terminated() {
            break;
        }
    }
    assert!(
        lifecycle.is_terminated(),
        "the wake drain must see the request and terminate the lifecycle"
    );
    // The bus lock stays held, so the wake join finishes only at the stop
    // deadline. Paused time proves neither side of that deadline is early.
    tokio::time::advance(Duration::from_millis(99)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(
        !system.is_finished(),
        "the stop must not finish before the requested deadline"
    );
    tokio::time::advance(Duration::from_millis(2)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(
        system.is_finished(),
        "the stop must finish after the requested deadline"
    );
    let result = tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("the system must finish after the drain")
        .expect("system join");
    assert!(result.is_ok(), "system returned {result:?}");
    assert!(owner.is_stopped());
    assert_eq!(owner.running(), 0);
    assert!(registry.read().await.find_all().is_empty());
    drop(bus_guard);
}

#[tokio::test]
async fn partial_start_with_one_agent_admitted_stops_cleanly_on_request() {
    let src = r#"use
  llm.reason

agent first
  on start
    result = reason "first on start"
    say result

agent second
  on start
    result = reason "second on start"
    say result

warden boss
  manages [first]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 60s then escalate

system partial
  use
    f: first
    s: second
"#;
    let (providers, mut events) = ProbeProvider::providers(
        vec![
            ("first on start", Probe::Reply),
            ("second on start", Probe::Reply),
        ],
        None,
    );
    let snapshots: SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::<WardenSnapshot>::new()));
    let program = parse_program(src);
    let mut runtime = SystemRuntime::new(&system_decl(&program), &program, providers, None, None)
        .unwrap()
        .with_shared_warden_snapshots(snapshots.clone());
    let lifecycle = runtime.ensure_lifecycle();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let stop = system_stop(&runtime);

    let snapshots_guard = snapshots.write().await;
    let system = tokio::spawn(async move { runtime.start().await });
    wait_until!(registry.read().await.find_by_name("first").len() == 1);
    let registry_guard = registry.write().await;
    drop(snapshots_guard);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(!system.is_finished(), "the second agent must be blocked");

    let run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "partial start returned {result:?}");
        Ok(())
    }));
    let stop_for_task = stop.clone();
    let stop_task = tokio::spawn(async move {
        let mut run = run;
        stop_program_work(&stop_for_task, Duration::from_secs(10), &mut run).await
    });
    wait_until!(lifecycle.is_terminated());
    drop(registry_guard);
    let clean = tokio::time::timeout(Duration::from_secs(10), stop_task)
        .await
        .expect("stop task returned")
        .expect("stop task join");
    assert!(clean, "the partial start stop must end cleanly");
    assert!(events.try_recv().is_err(), "no agent may run on start");
    assert_eq!(owner.running(), 0);
    assert!(owner.owned_instances().is_empty());
    assert!(registry.read().await.find_all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_with_a_dropped_gate_does_not_restart() {
    let src = r#"use
  llm.reason

agent worker
  on start
    result = reason "worker boot"
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 60s then escalate
"#;
    let program = parse_program(src);
    let warden_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) => Some(w.clone()),
            _ => None,
        })
        .expect("warden declaration");
    let (providers, _events) = ProbeProvider::providers(vec![], None);
    let mut runtime =
        forge::runtime::warded::WardedRuntime::new(warden_decl, &program, providers, None);
    let bus = runtime.event_bus().clone();
    let mut restarted = bus.write().await.subscribe("WardenRestarted", "test", None);
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    runtime.set_start_gate(gate_rx);
    runtime.spawn_all().await.expect("spawn_all");
    drop(gate_tx);

    let result = tokio::time::timeout(Duration::from_secs(5), runtime.run())
        .await
        .expect("the warden must finish after the refusal");
    assert!(
        result.is_ok(),
        "the refusal must end supervision cleanly: {result:?}"
    );
    assert!(
        restarted.try_recv().is_err(),
        "a dropped gate must not restart the agent"
    );
    assert!(runtime
        .instance_registry()
        .read()
        .await
        .find_all()
        .is_empty());
}

// ── Correction 2 (#643, PR #816) ─────────────────────────────────────────────

async fn assert_no_work_left(
    lifecycle: &AgentLifecycle,
    owner: &RunOwner,
    registry: &SharedInstanceRegistry,
) {
    assert!(
        lifecycle.is_terminated(),
        "the stop must terminate the lifecycle"
    );
    assert_eq!(owner.running(), 0, "the stop must leave no task behind");
    assert_eq!(
        owner.cleanup_running(),
        0,
        "the stop must leave no cleanup task behind"
    );
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must leave no owned instance behind"
    );
    assert!(
        registry.read().await.find_all().is_empty(),
        "the stop must leave no registered instance behind"
    );
}

fn overflow_payload() -> EventPayload {
    EventPayload {
        event_name: "Overflow".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_during_overflow_stop_keeps_the_overflow_error() {
    let src = r#"use
  llm.reason

agent worker
  on start
    result = reason "hold"
    say result

system noisy
  use
    w: worker
"#;
    let (providers, mut events) = ProbeProvider::providers(vec![("hold", Probe::Never)], None);
    let program = parse_program(src);
    let config = forge::config::SystemConfig {
        max_agents: None,
        max_memory_mb: None,
        inbox_capacity: Some(1),
    };
    let bus = EventBus::new_shared(None);
    let registry = empty_registry();
    let mut runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        providers,
        None,
        Some(&config),
    )
    .unwrap()
    .with_shared_infrastructure(bus.clone(), registry.clone());
    let lifecycle = runtime.ensure_lifecycle();
    let owner = runtime.run_owner().clone();
    let stop = system_stop(&runtime);
    let release = Arc::new(tokio::sync::Notify::new());
    let release_for_task = release.clone();
    let _held = owner
        .spawn_cleanup(async move { release_for_task.notified().await })
        .expect("cleanup admitted");
    let (full_tx, _keep_full) = tokio::sync::mpsc::channel::<EventPayload>(1);
    bus.write()
        .await
        .subscribe_into("Overflow", "full", None, full_tx.clone());
    full_tx
        .try_send(overflow_payload())
        .expect("prefill full subscriber");
    let system = tokio::spawn(async move { runtime.start().await });
    wait_for_event(&mut events, "hold").await;
    bus.write().await.publish(&overflow_payload());
    wait_until!(owner.is_stopped());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    stop.system.as_ref().unwrap().request_stop(deadline);
    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), system)
        .await
        .expect("system join")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::InboxOverflow { .. })),
        "overflow error must win over the request, got {result:?}"
    );
    assert_no_work_left(&lifecycle, &owner, &registry).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_during_exit_stop_keeps_the_exit_error() {
    let src = r#"agent exiter
  on start
    proc.exit(7)

system exiting
  use
    e: exiter
"#;
    let program = parse_program(src);
    let mut runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        mock_providers(),
        None,
        None,
    )
    .unwrap();
    let lifecycle = runtime.ensure_lifecycle();
    let owner = runtime.run_owner().clone();
    let registry = runtime.instance_registry().clone();
    let stop = system_stop(&runtime);
    let release = Arc::new(tokio::sync::Notify::new());
    let release_for_task = release.clone();
    let _held = owner
        .spawn_cleanup(async move { release_for_task.notified().await })
        .expect("cleanup admitted");
    let system = tokio::spawn(async move { runtime.start().await });
    wait_until!(owner.is_stopped());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    stop.system.as_ref().unwrap().request_stop(deadline);
    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), system)
        .await
        .expect("system join")
        .expect("system task join");
    assert!(
        matches!(result, Err(RuntimeError::Exit(7))),
        "exit error must win over the request, got {result:?}"
    );
    assert_no_work_left(&lifecycle, &owner, &registry).await;
}

#[derive(Clone, Copy)]
enum StopPhase {
    BeforeStart,
    Routing,
    Spawn,
    Running,
    Drain,
}

async fn run_stop_phase(phase: StopPhase) {
    match phase {
        StopPhase::BeforeStart => {
            let src = r#"agent worker
  on start
    say "must not start"

system early
  use
    w: worker
"#;
            let program = parse_program(src);
            let mut runtime = SystemRuntime::new(
                &system_decl(&program),
                &program,
                mock_providers(),
                None,
                None,
            )
            .unwrap();
            let lifecycle = runtime.ensure_lifecycle();
            let owner = runtime.run_owner().clone();
            let registry = runtime.instance_registry().clone();
            let stop = system_stop(&runtime);
            stop.system
                .as_ref()
                .unwrap()
                .request_stop(tokio::time::Instant::now() + Duration::from_secs(10));
            let result = tokio::time::timeout(Duration::from_secs(10), runtime.start())
                .await
                .expect("before-start stop hung");
            assert!(result.is_ok(), "before-start stop returned {result:?}");
            assert_no_work_left(&lifecycle, &owner, &registry).await;
        }
        StopPhase::Routing => {
            let src = r#"use
  llm.reason

event Go
  n: Number

agent first
  on Go(n: Number)
    say "first"

agent second
  on Go(n: Number)
    say "second"

system routed
  use
    a: first
    b: second
  a >> b
"#;
            let program = parse_program(src);
            let registry = empty_registry();
            let bus = EventBus::new_shared(None);
            let mut runtime = SystemRuntime::new(
                &system_decl(&program),
                &program,
                mock_providers(),
                None,
                None,
            )
            .unwrap()
            .with_shared_infrastructure(bus.clone(), registry.clone());
            let lifecycle = runtime.ensure_lifecycle();
            let owner = runtime.run_owner().clone();
            let stop = system_stop(&runtime);
            let state_bus_guard = bus.read().await;
            let mut run = Box::pin(runtime.start());
            tokio::select! {
                biased;
                result = run.as_mut() => panic!("routing phase ended before the stop: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            stop.system
                .as_ref()
                .unwrap()
                .request_stop(tokio::time::Instant::now() + Duration::from_secs(10));
            drop(state_bus_guard);
            let result = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("routing stop hung");
            assert!(result.is_ok(), "routing stop returned {result:?}");
            assert_no_work_left(&lifecycle, &owner, &registry).await;
        }
        StopPhase::Spawn => {
            let src = r#"use
  llm.reason

agent first
  on start
    result = reason "first on start"
    say result

warden boss
  manages [first]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 3 per 60s then escalate

system partial
  use
    f: first
"#;
            let (providers, mut events) =
                ProbeProvider::providers(vec![("first on start", Probe::Reply)], None);
            let snapshots: SharedWardenSnapshots =
                Arc::new(tokio::sync::RwLock::new(Vec::<WardenSnapshot>::new()));
            let program = parse_program(src);
            let mut runtime =
                SystemRuntime::new(&system_decl(&program), &program, providers, None, None)
                    .unwrap()
                    .with_shared_warden_snapshots(snapshots.clone());
            let lifecycle = runtime.ensure_lifecycle();
            let owner = runtime.run_owner().clone();
            let registry = runtime.instance_registry().clone();
            let stop = system_stop(&runtime);
            let snapshots_guard = snapshots.write().await;
            let system = tokio::spawn(async move { runtime.start().await });
            wait_until!(registry.read().await.find_by_name("first").len() == 1);
            stop.system
                .as_ref()
                .unwrap()
                .request_stop(tokio::time::Instant::now() + Duration::from_secs(10));
            let result = tokio::time::timeout(Duration::from_secs(10), system)
                .await
                .expect("spawn stop hung")
                .expect("system task join");
            drop(snapshots_guard);
            assert!(result.is_ok(), "spawn stop returned {result:?}");
            assert!(
                events.try_recv().is_err(),
                "a stop during spawn must not run on start"
            );
            assert_no_work_left(&lifecycle, &owner, &registry).await;
        }
        StopPhase::Running => {
            let src = r#"use
  llm.reason

event Go
  n: Number

agent worker
  subscribe Go
  on Go(n: Number)
    result = reason "busy call"
    say result

system busy
  use
    w: worker
"#;
            let (providers, mut events) =
                ProbeProvider::providers(vec![("busy call", Probe::Never)], None);
            let program = parse_program(src);
            let mut runtime =
                SystemRuntime::new(&system_decl(&program), &program, providers, None, None)
                    .unwrap();
            let lifecycle = runtime.ensure_lifecycle();
            let owner = runtime.run_owner().clone();
            let registry = runtime.instance_registry().clone();
            let bus = runtime.event_bus().clone();
            let stop = system_stop(&runtime);
            let system = tokio::spawn(async move { runtime.start().await });
            wait_until!(bus.read().await.subscriber_count("Go") > 0);
            bus.read().await.publish(&EventPayload {
                event_name: "Go".to_string(),
                args: Vec::new(),
                source_agent: "test".to_string(),
                fields: HashMap::from([(
                    "n".to_string(),
                    forge::runtime::confidence::ConfidentValue::deterministic(
                        forge::runtime::confidence::Value::Number(1.0),
                    ),
                )]),
            });
            wait_for_event(&mut events, "busy call").await;
            stop.system
                .as_ref()
                .unwrap()
                .request_stop(tokio::time::Instant::now() + Duration::from_secs(10));
            let result = tokio::time::timeout(Duration::from_secs(10), system)
                .await
                .expect("running stop hung")
                .expect("system task join");
            assert!(result.is_ok(), "running stop returned {result:?}");
            assert_no_work_left(&lifecycle, &owner, &registry).await;
            assert_eq!(bus.read().await.subscriber_count("Go"), 0);
        }
        StopPhase::Drain => {
            let src = r#"use
  llm.reason

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1s
    precision: high
    mode: spawn
    emit: Beat
  on start
    result = reason "worker boot"
    say result

system scheduled
  use
    w: worker
"#;
            let (providers, mut events) =
                ProbeProvider::providers(vec![("worker boot", Probe::Reply)], None);
            let tracer = Tracer::with_capture();
            let clock = TestClock::new();
            let dir = tempfile::tempdir().unwrap();
            let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
            let program = parse_program(src);
            let mut runtime = SystemRuntime::new(
                &system_decl(&program),
                &program,
                providers,
                Some(tracer.clone()),
                None,
            )
            .unwrap()
            .with_shared_storage(storage)
            .with_clock(Arc::new(clock.clone()));
            let lifecycle = runtime.ensure_lifecycle();
            let owner = runtime.run_owner().clone();
            let registry = runtime.instance_registry().clone();
            let bus = runtime.event_bus().clone();
            let stop = system_stop(&runtime);
            let release = Arc::new(tokio::sync::Notify::new());
            let release_for_task = release.clone();
            let _held = owner
                .spawn_cleanup(async move { release_for_task.notified().await })
                .expect("cleanup admitted");
            let system = tokio::spawn(async move { runtime.start().await });
            wait_for_event(&mut events, "worker boot").await;
            let bus_guard = bus.write().await;
            clock.set(2_000);
            tokio::time::advance(Duration::from_secs(2)).await;
            for _ in 0..200 {
                tokio::task::yield_now().await;
                if fired_count(&tracer) > 0 {
                    break;
                }
            }
            assert!(
                fired_count(&tracer) > 0,
                "the schedule must fire into the blocked dispatch"
            );
            tokio::time::advance(Duration::from_secs(5)).await;
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
            assert!(
                !system.is_finished(),
                "the system must be in the wake drain"
            );
            assert!(
                !lifecycle.is_terminated(),
                "a normal drain leaves the lifecycle open"
            );
            release.notify_one();
            stop.system
                .as_ref()
                .unwrap()
                .request_stop(tokio::time::Instant::now() + Duration::from_millis(100));
            for _ in 0..200 {
                tokio::task::yield_now().await;
                if lifecycle.is_terminated() {
                    break;
                }
            }
            drop(bus_guard);
            let result = tokio::time::timeout(Duration::from_secs(5), system)
                .await
                .expect("drain stop hung")
                .expect("system task join");
            assert!(result.is_ok(), "drain stop returned {result:?}");
            assert_no_work_left(&lifecycle, &owner, &registry).await;
        }
    }
}

#[test]
fn request_at_each_phase_leaves_no_task_behind() {
    let phases = [
        StopPhase::BeforeStart,
        StopPhase::Routing,
        StopPhase::Spawn,
        StopPhase::Running,
        StopPhase::Drain,
    ];
    for phase in phases {
        let runtime = if matches!(phase, StopPhase::Drain) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("paused runtime")
        } else {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("multi-thread runtime")
        };
        runtime.block_on(run_stop_phase(phase));
    }
}

// ── Correction 3 (#643, PR #816) ─────────────────────────────────────────────

#[tokio::test]
async fn first_detached_child_error_wins_in_one_round() {
    let src = r#"agent first
  on start
    proc.exit(3)

agent second
  on start
    proc.exit(5)

agent parent
  on start
    spawn first as "a"
    spawn second as "b"

system exits
  use
    p: parent
"#;
    let program = parse_program(src);
    let runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        mock_providers(),
        None,
        None,
    )
    .unwrap();
    let result = runtime.start().await;
    assert!(
        matches!(result, Err(RuntimeError::Exit(3))),
        "the first detached child's terminal error must win, got {result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_stop_is_harmless_twice_and_after_end() {
    let src = r#"use
  llm.reason

agent worker
  on start
    result = reason "hold"
    say result

system busy
  use
    w: worker
"#;
    let (providers, mut events) = ProbeProvider::providers(vec![("hold", Probe::Never)], None);
    let program = parse_program(src);
    let runtime =
        SystemRuntime::new(&system_decl(&program), &program, providers, None, None).unwrap();
    let owner = runtime.run_owner().clone();
    let stop = system_stop(&runtime);
    let system = tokio::spawn(async move { runtime.start().await });
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let result = system.await.expect("system join");
        assert!(result.is_ok(), "stopped system returned {result:?}");
        Ok(())
    }));
    wait_for_event(&mut events, "hold").await;
    assert!(
        stop_program_work(&stop, Duration::from_secs(10), &mut run).await,
        "the first system stop must be clean"
    );
    assert!(
        stop_program_work(&stop, Duration::from_secs(10), &mut run).await,
        "a second system stop is harmless"
    );
    assert_eq!(owner.running(), 0);

    let src = r#"agent worker
  on start
    say "done"

system finished
  use
    w: worker
"#;
    let program = parse_program(src);
    let runtime = SystemRuntime::new(
        &system_decl(&program),
        &program,
        mock_providers(),
        None,
        None,
    )
    .unwrap();
    let owner = runtime.run_owner().clone();
    let stop = system_stop(&runtime);
    runtime.start().await.expect("system must end normally");
    let mut run: Option<RunFuture<'static>> = None;
    assert!(
        stop_program_work(&stop, Duration::from_secs(10), &mut run).await,
        "stopping an ended system must be clean"
    );
    assert!(
        stop_program_work(&stop, Duration::from_secs(10), &mut run).await,
        "stopping an ended system twice is harmless"
    );
    assert_eq!(owner.running(), 0);
}
