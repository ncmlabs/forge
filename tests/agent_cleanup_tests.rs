// FORGE agent cleanup tests — issues #590, #637
//
// Verifies that timers, background commands, worktrees and shutdown traces are
// cleaned up on every agent exit path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration as StdDuration, Instant};

use async_trait::async_trait;
use forge::ast::*;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::AgentProcess;
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::instance_registry::{InstanceRegistry, ProcessState};
use forge::runtime::storage::ForgeStorage;
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;

// ── Helpers ──────────────────────────────────────────────────────────────────

fn spanned<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

fn empty_program() -> Program {
    Program {
        boundary: None,
        items: vec![],
    }
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default("mock response");
    mock_registry_with(Arc::new(mock))
}

fn mock_registry_with(provider: Arc<dyn forge::llm::LLMProvider>) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", provider);
    Arc::new(registry)
}

fn timer_field(name: &str, secs: u64) -> Spanned<TimerField> {
    spanned(TimerField {
        name: spanned(name.to_string()),
        duration: spanned(Duration {
            value: secs,
            unit: DurationUnit::Seconds,
        }),
    })
}

fn agent_with_handlers(
    name: &str,
    timers: Vec<Spanned<TimerField>>,
    handlers: Vec<Spanned<OnHandler>>,
) -> AgentDecl {
    AgentDecl {
        exportable: false,
        name: spanned(name.into()),
        lifecycle: None,
        memory: vec![],
        memory_persistent: false,
        knowledge: None,
        allows: Vec::new(),
        timers,
        schedules: vec![],
        correlates: vec![],
        webhooks: vec![],
        subscriptions: vec![],
        handlers,
        warden_override: Vec::new(),
        stuck_policy: None,
    }
}

fn start_handler(body: Vec<Spanned<Stmt>>) -> Spanned<OnHandler> {
    spanned(OnHandler {
        event: spanned("start".into()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body,
    })
}

fn start_timer(name: &str) -> Spanned<Stmt> {
    spanned(Stmt::StartTimer {
        name: spanned(name.into()),
        context: None,
    })
}

fn retire_self() -> Spanned<Stmt> {
    spanned(Stmt::Retire(Box::new(RetireStmt {
        target: None,
        knowledge_export: None,
    })))
}

fn timer_started(tracer: &Tracer, agent: &str, timer: &str) -> bool {
    tracer.captured_log().iter().any(|(name, value)| {
        name == "timer_started" && value["agent"] == agent && value["timer"] == timer
    })
}

async fn assert_no_timer_fired(agent: &mut AgentProcess) {
    tokio::time::sleep(StdDuration::from_secs(10)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        agent.timer_rx.try_recv().is_err(),
        "a cancelled timer still fired"
    );
}

// ── Step 1: every exit of run() cleans up resources ─────────────────────────

#[tokio::test(start_paused = true)]
async fn retire_in_on_start_cancels_timers() {
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "retirer",
        vec![timer_field("timeout", 5)],
        vec![start_handler(vec![start_timer("timeout"), retire_self()])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    let result = agent.run().await;
    assert!(result.is_ok(), "retire in on start failed: {result:?}");
    assert!(
        timer_started(&tracer, "retirer", "timeout"),
        "the timer never started before retire"
    );

    assert_no_timer_fired(&mut agent).await;
}

#[tokio::test(start_paused = true)]
async fn error_in_on_start_cancels_timers() {
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "failer",
        vec![timer_field("timeout", 5)],
        vec![start_handler(vec![
            start_timer("timeout"),
            spanned(Stmt::Give(spanned(Expr::Ident("missing".into())), vec![])),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    let result = agent.run().await;
    assert!(result.is_err(), "the failing on start handler returned Ok");
    assert!(
        timer_started(&tracer, "failer", "timeout"),
        "the timer never started before the handler errored"
    );

    assert_no_timer_fired(&mut agent).await;
}

// ── Step 2: Drop cleanup and RunOwner integration ────────────────────────────

struct GatedProvider {
    inner: MockProvider,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for GatedProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let release = self.release.lock().await.take();
        if let Some(rx) = release {
            let _ = rx.await;
        }
        self.inner.complete(request).await
    }
}

fn gated_registry() -> (
    Arc<ProviderRegistry>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let provider = GatedProvider {
        inner: MockProvider::new("mock").with_default("released"),
        entered: Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    };
    (
        mock_registry_with(Arc::new(provider)),
        entered_rx,
        release_tx,
    )
}

fn reason_say(text: &str) -> Spanned<Stmt> {
    spanned(Stmt::Say(spanned(Expr::Reason(ReasonExpr {
        prompt: Box::new(spanned(Expr::Template(vec![spanned(TemplatePart::Text(
            text.to_string(),
        ))]))),
        phase: None,
    }))))
}

#[tokio::test(start_paused = true)]
async fn aborted_mid_handler_cancels_timers() {
    let (registry, entered_rx, _release_tx) = gated_registry();
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "blocked",
        vec![timer_field("timeout", 5)],
        vec![start_handler(vec![
            start_timer("timeout"),
            reason_say("hold"),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        registry,
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    let handle = tokio::spawn(async move { agent.run().await });
    entered_rx
        .await
        .expect("handler never reached the gated provider");
    assert!(
        timer_started(&tracer, "blocked", "timeout"),
        "the timer never started before the abort"
    );

    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());

    let metrics = tokio::runtime::Handle::current().metrics();
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while metrics.num_alive_tasks() != 0 {
        assert!(
            Instant::now() < deadline,
            "timer task survived the agent abort"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(
        metrics.num_alive_tasks(),
        0,
        "timer task survived the agent abort"
    );
}

static CWD_LOCK: Mutex<()> = Mutex::new(());
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    old_cwd: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

impl TempRepo {
    fn new() -> Self {
        let lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cwd = std::env::current_dir().expect("current directory");
        let id = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("forge-agent-cleanup-{}-{}", std::process::id(), id));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_agent_with_owner_removes_worktree_before_stop_returns() {
    let repo = TempRepo::new();
    let branch = format!("feature/cleanup-{}", std::process::id());
    let worktree = forge::runtime::sandbox::create_worktree(&branch)
        .await
        .expect("create worktree");
    assert!(worktree.path().exists());
    let worktree_path = worktree.path().to_path_buf();

    let (registry, entered_rx, _release_tx) = gated_registry();
    let owner = RunOwner::new();
    let mut decl = agent_with_handlers(
        "worker",
        vec![],
        vec![start_handler(vec![reason_say("hold")])],
    );
    decl.subscriptions = vec![spanned(SubscribeDecl {
        event_name: spanned("Ping".into()),
        filter: None,
    })];
    let bus = EventBus::new_shared(None);
    let mut agent = AgentProcess::new(
        decl,
        None,
        registry,
        None,
        empty_program(),
        None,
        None,
        None,
    )
    .with_working_dir(worktree)
    .with_run_owner(owner.clone())
    .with_event_bus(bus.clone())
    .await;

    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let handle = owner
        .try_spawn(async move { agent.run().await })
        .expect("agent task admitted");
    entered_rx
        .await
        .expect("handler never reached the gated provider");

    let outstanding = owner
        .stop(&instance_registry, None, StdDuration::from_secs(5))
        .await;
    assert_eq!(outstanding, 0, "owner reported outstanding tasks");
    assert!(
        !worktree_path.exists(),
        "worktree survived owner.stop() returning 0"
    );
    assert!(handle.await.unwrap_err().is_cancelled());

    drop(repo);
}

// ── Step 3: armed shutdown trace on abort and panic ──────────────────────────

fn shutdown_events(tracer: &Tracer, agent: &str) -> Vec<String> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, value)| name == "AgentShutdown" && value["agent"] == agent)
        .map(|(_, value)| value["reason"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn abort_before_first_poll_traces_one_aborted_shutdown() {
    let tracer = Tracer::with_capture();
    let mut agent = AgentProcess::new(
        agent_with_handlers(
            "early",
            vec![],
            vec![start_handler(vec![reason_say("never")])],
        ),
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );
    agent.arm_for_run();

    let handle = tokio::spawn(async move { agent.run().await });
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());

    assert!(
        !tracer
            .captured_log()
            .iter()
            .any(|(name, _)| name == "AgentStarted"),
        "the aborted task was polled before the abort"
    );
    assert_eq!(shutdown_events(&tracer, "early"), vec!["aborted"]);
}

#[tokio::test]
async fn abort_mid_handler_traces_one_aborted_shutdown() {
    let (registry, entered_rx, _release_tx) = gated_registry();
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers("mid", vec![], vec![start_handler(vec![reason_say("hold")])]);
    let mut agent = AgentProcess::new(
        decl,
        None,
        registry,
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );
    agent.arm_for_run();

    let handle = tokio::spawn(async move { agent.run().await });
    entered_rx
        .await
        .expect("handler never reached the gated provider");
    assert!(
        tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "HandlerStarted" && value["agent"] == "mid"),
        "the handler did not start before the abort"
    );

    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    assert_eq!(shutdown_events(&tracer, "mid"), vec!["aborted"]);
}

#[tokio::test]
async fn normal_retire_traces_one_shutdown() {
    let tracer = Tracer::with_capture();
    let mut agent = AgentProcess::new(
        agent_with_handlers("retirer", vec![], vec![start_handler(vec![retire_self()])]),
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    assert!(agent.run().await.is_ok());
    drop(agent);
    assert_eq!(shutdown_events(&tracer, "retirer"), vec!["retire"]);
}

#[tokio::test]
async fn dispatch_only_use_traces_no_shutdown() {
    let tracer = Tracer::with_capture();
    let handler = spanned(OnHandler {
        event: spanned("greet".into()),
        params: vec![],
        payload_type: None,
        requires: vec![],
        body: vec![spanned(Stmt::Give(
            spanned(Expr::Template(vec![spanned(TemplatePart::Text(
                "ok".into(),
            ))])),
            vec![],
        ))],
    });
    let agent = AgentProcess::new(
        agent_with_handlers("dispatcher", vec![], vec![handler]),
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );

    agent.dispatch("greet", HashMap::new()).await.unwrap();
    drop(agent);
    assert!(shutdown_events(&tracer, "dispatcher").is_empty());
}

struct PanicProvider {
    inner: MockProvider,
}

#[async_trait]
impl LLMProvider for PanicProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        panic!("provider panic");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_handler_traces_one_panic_shutdown() {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(PanicProvider {
            inner: MockProvider::new("mock"),
        }),
    );
    let tracer = Tracer::with_capture();
    let decl = agent_with_handlers(
        "panicker",
        vec![],
        vec![start_handler(vec![reason_say("boom")])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        Arc::new(registry),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    );
    agent.arm_for_run();

    let handle = tokio::spawn(async move { agent.run().await });
    assert!(handle.await.unwrap_err().is_panic());
    assert_eq!(shutdown_events(&tracer, "panicker"), vec!["panic"]);
}

// ── Correction 1: shutdown flag timing and early error exits ─────────────────

#[tokio::test]
async fn abort_while_shutdown_is_suspended_traces_one_aborted_shutdown() {
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let mut decl = agent_with_handlers(
        "suspended",
        vec![],
        vec![start_handler(vec![retire_self()])],
    );
    decl.subscriptions = vec![spanned(SubscribeDecl {
        event_name: spanned("Ping".into()),
        filter: None,
    })];
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    )
    .with_event_bus(bus.clone())
    .await;

    // Hold the bus write guard so shutdown suspends in its drain step.
    let guard = bus.write().await;
    let handle = tokio::spawn(async move { agent.run().await });
    tokio::task::yield_now().await;
    assert!(
        shutdown_events(&tracer, "suspended").is_empty(),
        "shutdown traced before it was aborted"
    );

    handle.abort();
    drop(guard);
    assert!(handle.await.unwrap_err().is_cancelled());
    assert_eq!(shutdown_events(&tracer, "suspended"), vec!["aborted"]);
}

#[tokio::test]
async fn startup_error_traces_one_error_shutdown_and_no_aborted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).expect("storage"));
    storage
        .store("agent:broken:memory", "{ definitely not json")
        .expect("store corrupt memory");
    let tracer = Tracer::with_capture();
    let mut agent = AgentProcess::new(
        agent_with_handlers("broken", vec![], vec![]),
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        Some(storage),
        None,
        None,
    );

    assert!(agent.run().await.is_err());
    drop(agent);
    assert_eq!(shutdown_events(&tracer, "broken"), vec!["error"]);
}

// ── Buffered events are dropped once the run is stopped ──────────────────────

/// Guards: `drain_event_sink` drops an agent's buffered emits once its owner is
/// stopped.
/// Fails without this change: the buffered event is published to a foreign
/// subscriber after the owner was sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_events_are_not_published_after_owner_stop() {
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let owner = RunOwner::new();
    let decl = agent_with_handlers(
        "emitter",
        vec![],
        vec![start_handler(vec![
            spanned(Stmt::Emit(spanned("Ping".into()), vec![])),
            retire_self(),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        empty_program(),
        None,
        None,
        None,
    )
    .with_run_owner(owner.clone())
    .with_event_bus(bus.clone())
    .await;

    let (foreign_tx, mut foreign_rx) = tokio::sync::mpsc::channel(4);
    bus.write()
        .await
        .subscribe_into("Ping", "foreign", None, foreign_tx);
    // Hold the bus write guard so the drain blocks after taking the buffered
    // emit; the test seals the owner while it is blocked.
    let bus_guard = bus.write().await;
    let handle = tokio::spawn(async move { agent.run().await });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let done = tracer
                .captured_log()
                .iter()
                .any(|(name, value)| name == "HandlerCompleted" && value["agent"] == "emitter");
            if done {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("start handler must finish");
    owner.seal();
    drop(bus_guard);

    let result = tokio::time::timeout(StdDuration::from_secs(5), handle)
        .await
        .expect("agent must finish")
        .expect("agent task join");
    assert!(result.is_ok(), "agent run failed: {result:?}");
    assert!(
        foreign_rx.try_recv().is_err(),
        "a stopped owner's buffered event was published"
    );
}

// ── Correction 2: owner reaches resources; worktree waits for commands ───────

#[tokio::test]
async fn owner_tracks_agent_timer_task() {
    let (registry, entered_rx, _release_tx) = gated_registry();
    let owner = RunOwner::new();
    let decl = agent_with_handlers(
        "timed",
        vec![timer_field("timeout", 600)],
        vec![start_handler(vec![
            start_timer("timeout"),
            reason_say("hold"),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        registry,
        None,
        empty_program(),
        None,
        None,
        None,
    )
    .with_run_owner(owner.clone());

    let handle = tokio::spawn(async move { agent.run().await });
    entered_rx
        .await
        .expect("handler never reached the gated provider");
    assert_eq!(
        owner.running(),
        1,
        "owner must count the agent's timer task"
    );

    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while owner.running() != 0 {
        assert!(
            Instant::now() < deadline,
            "timer task must end when the agent is aborted"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(
        owner.running(),
        0,
        "timer task must end when the agent is aborted"
    );
}

#[cfg(unix)]
fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("failed to run mkfifo");
    assert!(status.success(), "mkfifo failed");
}

#[cfg(unix)]
struct KillPid(i32);

#[cfg(unix)]
impl Drop for KillPid {
    fn drop(&mut self) {
        let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

#[cfg(unix)]
fn assert_process_gone(pid: i32) {
    let result = unsafe { libc::kill(pid, 0) };
    assert_eq!(result, -1, "child process {pid} still exists");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "child process {pid} was not reaped"
    );
}

#[cfg(unix)]
fn background_sleep_handler(fifo: &Path) -> Spanned<OnHandler> {
    let script = format!("echo $$ > '{}' && exec sleep 600", fifo.display());
    let bind = spanned(Stmt::Bind(
        spanned("bg".into()),
        spanned(Expr::Command(CommandExpr {
            cmd: Box::new(spanned(Expr::Template(vec![spanned(TemplatePart::Text(
                script,
            ))]))),
            working_dir: None,
            timeout: Some(spanned(Duration {
                value: 600,
                unit: DurationUnit::Seconds,
            })),
            background: Some(spanned(true)),
            env: None,
        })),
    ));
    start_handler(vec![bind, reason_say("hold")])
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_with_worktree_waits_for_background_command_before_removing() {
    let repo = TempRepo::new();
    let branch = format!("feature/cmd-cleanup-{}", std::process::id());
    let worktree = forge::runtime::sandbox::create_worktree(&branch)
        .await
        .expect("create worktree");
    let worktree_path = worktree.path().to_path_buf();
    let fifo = repo.path.join("pid.fifo");
    mkfifo(&fifo);

    let (registry, entered_rx, _release_tx) = gated_registry();
    let owner = RunOwner::new();
    let mut decl = agent_with_handlers("worker", vec![], vec![background_sleep_handler(&fifo)]);
    decl.subscriptions = vec![spanned(SubscribeDecl {
        event_name: spanned("Ping".into()),
        filter: None,
    })];
    let bus = EventBus::new_shared(None);
    let mut agent = AgentProcess::new(
        decl,
        None,
        registry,
        None,
        empty_program(),
        None,
        None,
        None,
    )
    .with_working_dir(worktree)
    .with_run_owner(owner.clone())
    .with_event_bus(bus.clone())
    .await;

    let instance_registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let handle = owner
        .try_spawn(async move { agent.run().await })
        .expect("agent task admitted");
    entered_rx
        .await
        .expect("handler never reached the gated provider");

    let fifo_for_read = fifo.clone();
    let pid_text = tokio::task::spawn_blocking(move || {
        std::fs::read_to_string(&fifo_for_read).expect("read pid from fifo")
    })
    .await
    .expect("fifo read task");
    let pid: i32 = pid_text.trim().parse().expect("sleep pid");
    let _kill_guard = KillPid(pid);
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            std::fs::read_link(format!("/proc/{pid}/cwd")).expect("read sleep cwd"),
            worktree_path,
            "background command did not run in the worktree"
        );
    }
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "sleep process {pid} was not alive before the abort"
    );
    assert!(
        owner.running() >= 2,
        "owner must track the agent run and its background command tasks"
    );

    let outstanding = owner
        .stop(&instance_registry, None, StdDuration::from_secs(5))
        .await;
    assert_eq!(outstanding, 0, "owner reported outstanding tasks");
    assert!(
        !worktree_path.exists(),
        "worktree survived owner.stop() returning 0"
    );
    assert_process_gone(pid);
    assert!(handle.await.unwrap_err().is_cancelled());

    drop(repo);
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn agent_run_on_current_thread_awaits_worktree_removal_with_background_command() {
    let repo = TempRepo::new();
    let branch = format!("feature/current-thread-{}", std::process::id());
    let worktree = forge::runtime::sandbox::create_worktree(&branch)
        .await
        .expect("create worktree");
    let worktree_path = worktree.path().to_path_buf();
    let pid_file = repo.path.join("background.pid");
    let background = format!("echo $$ > '{}' && exec sleep 600", pid_file.display());
    let wait_started = format!(
        "while [ ! -s '{}' ]; do sleep 0.01; done",
        pid_file.display()
    );
    let command_stmt = |name: &str, script: String, background: bool| {
        spanned(Stmt::Bind(
            spanned(name.into()),
            spanned(Expr::Command(CommandExpr {
                cmd: Box::new(spanned(Expr::Template(vec![spanned(TemplatePart::Text(
                    script,
                ))]))),
                working_dir: None,
                timeout: Some(spanned(Duration {
                    value: 600,
                    unit: DurationUnit::Seconds,
                })),
                background: background.then(|| spanned(true)),
                env: None,
            })),
        ))
    };
    let decl = agent_with_handlers(
        "worker",
        vec![],
        vec![start_handler(vec![
            command_stmt("bg", background, true),
            command_stmt("started", wait_started, false),
            retire_self(),
        ])],
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        None,
        empty_program(),
        None,
        None,
        None,
    )
    .with_working_dir(worktree);

    let result = tokio::time::timeout(StdDuration::from_secs(15), agent.run()).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("agent run failed: {err}"),
        Err(_) => panic!("agent run did not finish on the current-thread runtime"),
    }
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("background command pid")
        .trim()
        .parse()
        .expect("pid");
    let _kill_guard = KillPid(pid);
    assert_process_gone(pid);
    assert!(
        !worktree_path.exists(),
        "agent run returned before the worktree was removed"
    );

    drop(repo);
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_during_finish_run_preserves_the_exit_result() {
    let repo = TempRepo::new();
    let branch = format!("feature/finish-{}", std::process::id());
    let worktree = forge::runtime::sandbox::create_worktree(&branch)
        .await
        .expect("create worktree");
    let worktree_path = worktree.path().to_path_buf();

    // A process in the worktree holds a reservation so finish_run's worktree
    // release cannot finish until the test lets it.
    let mut holder_command = tokio::process::Command::new("sh");
    holder_command
        .args(["-c", "sleep 60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    holder_command.current_dir(&worktree_path);
    let mut holder =
        forge::runtime::process_group::start(&mut holder_command).expect("start holder");

    let program = forge::parser::parse(
        r#"agent exiter
  on start
    proc.exit(7)
"#,
    )
    .expect("parse");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("exiter declaration");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let mut agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    )
    .with_working_dir(worktree)
    .with_event_bus(bus.clone())
    .await;
    let state = agent.process_state();
    let id = agent.identity().instance_id;
    registry
        .write()
        .await
        .register_with_id_with_state(id, "exiter", Some("x"), state.clone());

    // Hold the bus write guard so shutdown suspends draining events while
    // finish_run is in progress; the retire's stop limit cancels it there.
    let guard = bus.write().await;
    let target = tokio::spawn(async move { agent.run().await });
    let start = Instant::now();
    while state.get() != ProcessState::Stopping {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "exiter did not begin shutdown"
        );
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }

    // Paused virtual time orders the retire timeout before the test's release
    // without a wall-clock margin: the retire timeout is registered at the
    // frozen instant, the test's sleep ends one millisecond later, and the
    // runtime advances to the retire timeout first.
    tokio::time::pause();
    let killer = tokio::spawn(async move {
        TaskExecutor::new(
            forge::parser::parse("fn main\n  retire \"x\"\n").expect("parse"),
            mock_registry(),
            None,
        )
        .with_stdout_echo(false)
        .with_instance_registry(registry)
        .run()
        .await
    });
    tokio::time::sleep(forge::cli_signal::STOP_LIMIT + StdDuration::from_millis(1)).await;
    drop(guard);
    tokio::time::resume();

    let killer_result = tokio::time::timeout(StdDuration::from_secs(15), killer)
        .await
        .expect("retire run did not finish")
        .expect("retire task panicked");
    assert!(
        killer_result.is_ok(),
        "retire run must succeed: {killer_result:?}"
    );
    assert!(
        !target.is_finished(),
        "the target must still be finishing its worktree cleanup"
    );

    holder.kill();
    let _ = holder.wait().await.expect("reap the holder");
    let target_result = tokio::time::timeout(StdDuration::from_secs(15), target)
        .await
        .expect("target did not finish after the holder exited")
        .expect("target task panicked");
    assert!(
        matches!(
            target_result,
            Err(forge::runtime::executor::RuntimeError::Exit(7))
        ),
        "cancellation during finish_run must preserve Exit(7), got {target_result:?}"
    );
    assert!(
        !worktree_path.exists(),
        "the worktree must be removed before the target returns"
    );

    drop(repo);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_run_closes_the_inbox_and_forgets_the_owned_instance() {
    let dir = tempfile::tempdir().expect("temp dir");
    let started = dir.path().join("handler.started");
    let release = dir.path().join("handler.release");
    let source = format!(
        r#"event Ping
  n: Number

agent worker
  subscribe Ping
  on start
    r = command ["sh", "-c", "printf started > '{started}'; while [ ! -e '{release}' ]; do sleep 0.02; done"] timeout 30s
    say "done"
"#,
        started = started.display(),
        release = release.display(),
    );
    let program = forge::parser::parse(&source).expect("parse");
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("worker declaration");
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let agent = AgentProcess::new(
        decl,
        None,
        mock_registry(),
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    )
    .with_identity_token()
    .with_event_bus(bus.clone())
    .await;
    let owner = RunOwner::new();
    let id = agent.identity().instance_id;
    let state = agent.process_state();
    assert!(owner.own_instance(id), "owner must admit the instance");
    let mut agent = agent.with_run_owner(owner.clone());
    registry
        .write()
        .await
        .register_with_id_with_state(id, "worker", Some("w"), state.clone());
    bus.read().await.publish(&EventPayload {
        event_name: "Ping".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });

    let started_path = started.clone();
    let killer = tokio::spawn(async move {
        let start = Instant::now();
        while !started_path.exists() {
            assert!(
                start.elapsed() < StdDuration::from_secs(10),
                "the target handler did not start"
            );
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        TaskExecutor::new(
            forge::parser::parse("fn main\n  retire \"w\"\n").expect("parse"),
            mock_registry(),
            None,
        )
        .with_stdout_echo(false)
        .with_instance_registry(registry)
        .run()
        .await
    });

    let target_future = agent.run();
    let (target_result, killer_join) = tokio::time::timeout(StdDuration::from_secs(20), async {
        tokio::join!(target_future, killer)
    })
    .await
    .expect("the target or the retire did not finish");
    let killer_result = killer_join.expect("retire task panicked");
    assert!(
        target_result.is_ok(),
        "the aborted target run must end without an error: {target_result:?}"
    );
    assert!(
        killer_result.is_ok(),
        "retire run must succeed: {killer_result:?}"
    );

    let log = tracer.captured_log();
    let undelivered: Vec<_> = log
        .iter()
        .filter(|(name, value)| {
            name == "event_delivery_failed"
                && value["event_name"] == "Ping"
                && value["target_agent"] == "worker"
        })
        .collect();
    assert!(
        !undelivered.is_empty(),
        "aborting the agent must close its inbox and trace the undelivered event: {log:?}"
    );
    assert!(
        undelivered
            .iter()
            .all(|(_, value)| value["reason"] == "agent ended"),
        "the delivery failure must come from the closed inbox: {undelivered:?}"
    );
    assert!(
        !owner.owned_instances().contains(&id),
        "aborting the agent must forget its owned instance"
    );
}
