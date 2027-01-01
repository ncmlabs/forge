// Acceptance tests for run ownership (#656): plan acceptance items 3, 6 and 8.
// Tests only. Synchronization uses channels, Notify, FIFOs and paused time.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use forge::ast::ScheduleMode;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent_lifecycle::AgentLifecycle;
use forge::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, Notify};

#[path = "owner_harness.rs"]
#[allow(dead_code)]
mod owner_harness;
use owner_harness::{blueprint_from, mock_providers, parse_program, temp_storage};

// ── (3) correlation path: a held emit publishes nothing after stop ───────────

const CORRELATION_SRC: &str = r#"use
  llm.reason

event Inbound
  thread_ts: Text

agent specialist
  subscribe Inbound
  on Inbound(thread_ts: Text)
    say "specialist-handled"

fn main
  result = reason "hold"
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
    let gate = Arc::new(Notify::new());
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (dropped_tx, _dropped) = mpsc::unbounded_channel();
    let mut registry_providers = ProviderRegistry::new("mock");
    registry_providers.register(
        "mock",
        Arc::new(GatedMock {
            inner: MockProvider::new("mock"),
            gates: vec![("hold", gate.clone())],
            calls: Arc::new(AtomicUsize::new(0)),
            entered: entered_tx,
            dropped: dropped_tx,
        }),
    );
    let providers = Arc::new(registry_providers);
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
    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    let prompt = tokio::time::timeout(Duration::from_secs(5), entered.recv())
        .await
        .expect("run must reach its provider before the held emit")
        .expect("provider channel closed");
    assert!(prompt.contains("hold"), "unexpected call: {prompt}");
    let bus_guard = bus.write().await;
    gate.notify_one();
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

// ── (6) pool fallback: a spawned chain is owned by the run ───────────────────

const FALLBACK_CHAIN_SRC: &str = r#"use
  llm.reason

agent grandchild
  on start
    result = reason "grandchild probe"
    say "grandchild-finished"
    give "grandchild answer"

agent child
  on start
    spawn grandchild as "g"
    say "child-spawned"

task Worker
  needs input: Text
  gives Text
  do
    broken = 1 / 0
    give "worker answer"

task Backup
  needs input: Text
  gives Text
  do
    spawn child as "c"
    say "fallback-finished"
    give "fallback answer"

pool workers
  workers: Worker * 1
  strategy: fastest
  fallback: Backup

fn main
  result = workers.send("run", "probe")
  say result
"#;

const FALLBACK_CHAIN_OUTER_ERROR_SRC: &str = r#"use
  llm.reason

agent grandchild
  on start
    result = reason "grandchild probe"
    say "grandchild-finished"

agent child
  on start
    spawn grandchild as "g"
    say "child-spawned"

agent crosser
  on start
    result = reason "crossing probe"
    say "crosser-finished"

agent Parent
  on start
    result = workers.send("run", "probe")
    spawn crosser as "x"
    say "parent-finished"

task Worker
  needs input: Text
  gives Text
  do
    broken = 1 / 0
    give "worker answer"

task Backup
  needs input: Text
  gives Text
  do
    spawn child as "c"
    say "fallback-finished"
    give "fallback answer"

pool workers
  workers: Worker * 1
  strategy: fastest
  fallback: Backup

fn main
  spawn Parent as "p"
  say "main-finished"
"#;

/// Reports, on drop, a gated call that was abandoned instead of answered.
struct DropSignal {
    tx: mpsc::UnboundedSender<()>,
    armed: bool,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(());
        }
    }
}

/// A `MockProvider` behind per-prompt gates and counters.
struct GatedMock {
    inner: MockProvider,
    gates: Vec<(&'static str, Arc<Notify>)>,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedSender<String>,
    dropped: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl LLMProvider for GatedMock {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let prompt = req.prompt.clone();
        let _ = self.entered.send(prompt.clone());
        if let Some((_, gate)) = self.gates.iter().find(|(pat, _)| prompt.contains(*pat)) {
            let mut signal = DropSignal {
                tx: self.dropped.clone(),
                armed: true,
            };
            gate.notified().await;
            signal.armed = false;
        }
        self.inner.complete(req).await
    }
}

struct PoolHarness {
    executor: TaskExecutor,
    registry: SharedInstanceRegistry,
    owner: RunOwner,
    calls: Arc<AtomicUsize>,
    entered: mpsc::UnboundedReceiver<String>,
    dropped: mpsc::UnboundedReceiver<()>,
}

impl PoolHarness {
    fn new(src: &str, gates: Vec<(&'static str, Arc<Notify>)>, budget_usd: Option<f32>) -> Self {
        let tracer = Tracer::with_capture();
        let mut mock = MockProvider::new("mock");
        if budget_usd.is_some() {
            mock = mock.with_cost(Some(1.0), Some(1.0));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let (dropped_tx, dropped) = mpsc::unbounded_channel();
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(GatedMock {
                inner: mock,
                gates,
                calls: calls.clone(),
                entered: entered_tx,
                dropped: dropped_tx,
            }),
        );
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let mut executor = TaskExecutor::new(parse_program(src), Arc::new(providers), Some(tracer))
            .with_stdout_echo(false)
            .with_instance_registry(registry.clone())
            .with_run_owner(owner.clone());
        if let Some(budget) = budget_usd {
            executor = executor.with_cost_tracker(CostTracker::new(Some(budget), 100));
        }
        Self {
            executor,
            registry,
            owner,
            calls,
            entered,
            dropped,
        }
    }
}

/// Guards the pool fallback path: the fallback task's detached chain
/// (child -> grandchild) is tracked by the run, so success waits for the
/// grandchild before `run()` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_success_waits_for_the_chain() {
    let grandchild_gate = Arc::new(Notify::new());
    let PoolHarness {
        executor,
        registry,
        owner,
        calls,
        mut entered,
        dropped: _,
    } = PoolHarness::new(
        FALLBACK_CHAIN_SRC,
        vec![("grandchild probe", grandchild_gate.clone())],
        None,
    );

    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    let prompt = tokio::time::timeout(Duration::from_secs(5), entered.recv())
        .await
        .expect("the grandchild must reach its provider")
        .expect("provider channel closed");
    assert!(
        prompt.contains("grandchild probe"),
        "unexpected call: {prompt}"
    );
    assert!(
        !registry.read().await.find_by_name("grandchild").is_empty(),
        "the grandchild must be registered in the run's registry"
    );
    assert!(
        !run_task.is_finished(),
        "run() must wait for the detached grandchild"
    );
    grandchild_gate.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("the run must return once the chain is released")
        .expect("run join");
    assert!(
        result.is_ok(),
        "the fallback chain must succeed: {result:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the grandchild calls the provider"
    );
    let lines = executor.outputs();
    for line in ["fallback-finished", "child-spawned", "grandchild-finished"] {
        assert!(
            lines.iter().any(|out| out == line),
            "missing output {line:?}: {lines:?}"
        );
    }
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
}

/// Guards the pool fallback path: a terminal `BudgetExceeded` raised by the
/// detached grandchild fails the run with that typed error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_grandchild_budget_error_fails_the_run() {
    let PoolHarness {
        executor,
        registry: _,
        owner,
        calls,
        mut entered,
        dropped: _,
    } = PoolHarness::new(FALLBACK_CHAIN_SRC, vec![], Some(0.001));

    let err = tokio::time::timeout(Duration::from_secs(5), executor.run())
        .await
        .expect("the grandchild budget error must end the run")
        .expect_err("the grandchild's budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let prompt = entered
        .try_recv()
        .expect("the grandchild's call must reach the provider");
    assert!(
        prompt.contains("grandchild probe"),
        "unexpected call: {prompt}"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "grandchild-finished"),
        "the crossing grandchild must not complete: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must unregister everything the run owned"
    );
}

/// Guards the pool fallback path: an outer terminal error stops the detached
/// chain and leaves no owned instance registered afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_worker_chain_is_stopped_by_an_outer_terminal_error() {
    let grandchild_gate = Arc::new(Notify::new());
    let crosser_gate = Arc::new(Notify::new());
    let PoolHarness {
        executor,
        registry,
        owner,
        calls,
        mut entered,
        mut dropped,
    } = PoolHarness::new(
        FALLBACK_CHAIN_OUTER_ERROR_SRC,
        vec![
            ("grandchild probe", grandchild_gate),
            ("crossing probe", crosser_gate.clone()),
        ],
        Some(0.001),
    );

    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });
    let gate_task = async {
        loop {
            let prompt = entered
                .recv()
                .await
                .expect("the grandchild must reach its provider");
            if prompt.contains("grandchild probe") {
                break;
            }
            assert!(
                prompt.contains("crossing probe"),
                "unexpected call: {prompt}"
            );
        }
        crosser_gate.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run_task, gate_task)
    })
    .await
    .expect("the outer budget error must stop the chain");
    let err = result
        .expect("run join")
        .expect_err("the outer budget error must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the grandchild and the crosser each call the provider"
    );
    assert!(
        dropped.try_recv().is_ok(),
        "the held grandchild must be aborted, never completed"
    );
    let lines = executor.outputs();
    assert!(
        !lines.iter().any(|line| line == "grandchild-finished"),
        "the stopped grandchild must not complete: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line == "fallback-finished"),
        "the fallback must have run: {lines:?}"
    );
    assert_eq!(owner.running(), 0, "nothing the run owned is still running");
    assert!(
        owner.owned_instances().is_empty(),
        "the stop must unregister everything the run owned"
    );
    let reg = registry.read().await;
    assert!(
        reg.find_by_name("grandchild").is_empty(),
        "the grandchild must not be registered after the stop"
    );
    assert!(
        reg.find_by_name("child").is_empty(),
        "the child must not be registered after the stop"
    );
}

// ── (8) held worktree removal is outstanding at the stop deadline ────────────

#[cfg(unix)]
static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(unix)]
/// Held by `GitHold` for the whole `PATH` mutation, and taken by every
/// `git` spawn in this binary, so no other test can run git against the
/// wrapper while it is on `PATH`.
static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(unix)]
static NEXT_TEMP_REPO: AtomicUsize = AtomicUsize::new(0);

/// A real git repository entered as the process working directory.
#[cfg(unix)]
struct TempRepo {
    path: PathBuf,
    old_cwd: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
fn run_git(dir: &Path, args: &[&str]) {
    let _path_lock = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

#[cfg(unix)]
impl TempRepo {
    fn new() -> Self {
        let lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cwd = std::env::current_dir().expect("current directory");
        let id = NEXT_TEMP_REPO.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("forge-656-worktree-{}-{}", std::process::id(), id));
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

#[cfg(unix)]
impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.old_cwd);
        let _ = std::fs::remove_dir_all(&self.path);
    }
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
fn find_real_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH must be set");
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git must be on PATH");
}

#[cfg(unix)]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Puts a `git` wrapper at the front of `PATH` that forwards every command to
/// the real git except `git worktree remove`, which the test holds on a FIFO
/// until it releases it. This keeps the real worktree removal in flight instead
/// of guessing at a `git` timing.
#[cfg(unix)]
struct GitHold {
    _wrapper_dir: tempfile::TempDir,
    old_path: std::ffi::OsString,
    ready_fifo: PathBuf,
    release_fifo: PathBuf,
    // Dropped last, after `PATH` is restored, so the mutation is never
    // visible outside `PATH_LOCK`.
    _path_lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl GitHold {
    fn new() -> Self {
        let wrapper_dir = tempfile::tempdir().expect("git wrapper dir");
        let ready_fifo = wrapper_dir.path().join("ready.fifo");
        let release_fifo = wrapper_dir.path().join("release.fifo");
        mkfifo(&ready_fifo);
        mkfifo(&release_fifo);
        let real_git = find_real_git().to_string_lossy().to_string();
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"remove\" ]; then\n\
               printf 'ready\\n' > {}\n\
               read line < {} || true\n\
             fi\n\
             exec {} \"$@\"\n",
            shell_quote(&ready_fifo.to_string_lossy()),
            shell_quote(&release_fifo.to_string_lossy()),
            shell_quote(&real_git),
        );
        let wrapper = wrapper_dir.path().join("git");
        std::fs::write(&wrapper, script).expect("write git wrapper");
        let mut perms = std::fs::metadata(&wrapper)
            .expect("wrapper metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&wrapper, perms).expect("make wrapper executable");

        let old_path = std::env::var_os("PATH").expect("PATH must be set");
        let mut paths = vec![wrapper_dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old_path));
        let new_path = std::env::join_paths(paths).expect("join PATH");
        let path_lock = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("PATH", new_path);
        Self {
            _wrapper_dir: wrapper_dir,
            old_path,
            ready_fifo,
            release_fifo,
            _path_lock: path_lock,
        }
    }
}

#[cfg(unix)]
impl Drop for GitHold {
    fn drop(&mut self) {
        std::env::set_var("PATH", &self.old_path);
    }
}

const INLINE_WORKTREE_SRC: &str = r#"agent child
  on start
    say "child-done"

fn main
  spawn child as "c"
      isolate worktree "feature/656-held-worktree"
  say "main-finished"
"#;

/// Guards acceptance item 8: an inline agent owns a worktree whose removal is
/// held in a cleanup task. A short `RunOwner::stop` under paused time returns
/// at the deadline and reports the held removal as one outstanding unit;
/// releasing the hold lets the removal finish.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn inline_agent_held_worktree_removal_is_outstanding_at_stop_deadline() {
    let repo = TempRepo::new();
    let branch = "feature/656-held-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(
        !worktree.exists(),
        "the worktree must not exist before the run"
    );
    let git_hold = GitHold::new();
    let ready_fifo = git_hold.ready_fifo.clone();
    let release_fifo = git_hold.release_fifo.clone();
    // Hold both FIFOs open read/write: opening never blocks, and the guard
    // releases the held removal and closes the ready write end on any
    // failure, so the reader thread below cannot stay blocked.
    struct HoldRelease {
        _ready_writer: std::fs::File,
        release_writer: std::fs::File,
    }
    impl Drop for HoldRelease {
        fn drop(&mut self) {
            use std::io::Write;
            let _ = self.release_writer.write_all(b"go\n");
        }
    }
    let mut _hold_release = HoldRelease {
        _ready_writer: std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ready_fifo)
            .expect("open ready fifo read/write"),
        release_writer: std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release_fifo)
            .expect("open release fifo read/write"),
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut ready = String::new();
        std::io::BufReader::new(std::fs::File::open(&ready_fifo).expect("open ready fifo"))
            .read_line(&mut ready)
            .expect("read ready fifo");
        let _ = ready_tx.send(ready);
    });

    let tracer = Tracer::with_capture();
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(
        parse_program(INLINE_WORKTREE_SRC),
        mock_providers(),
        Some(tracer),
    )
    .with_stdout_echo(false)
    .with_instance_registry(registry.clone())
    .with_run_owner(owner.clone());
    let runner = executor.clone();
    let run_task = tokio::spawn(async move { runner.run().await });

    let ready = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("worktree removal must reach git")
    })
    .await
    .expect("ready join");
    assert_eq!(ready.trim(), "ready");
    assert!(worktree.exists(), "the worktree must exist while held");
    assert_eq!(
        owner.cleanup_running(),
        1,
        "the removal must be one tracked owner cleanup task"
    );
    assert_eq!(
        owner.owned_instances().len(),
        1,
        "the inline agent must be owned by the run"
    );
    assert!(
        !run_task.is_finished(),
        "normal completion must wait for the worktree removal"
    );

    let deadline = Duration::from_millis(200);
    let start = tokio::time::Instant::now();
    let stop_task = tokio::spawn({
        let owner = owner.clone();
        let registry = registry.clone();
        async move { owner.stop(&registry, None, deadline).await }
    });
    while !owner.is_stopped() {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(deadline + Duration::from_millis(1)).await;
    let outstanding = stop_task.await.expect("stop join");
    assert_eq!(
        outstanding, 1,
        "the held worktree removal must be reported as one outstanding unit"
    );
    assert!(
        tokio::time::Instant::now() - start >= deadline,
        "stop returned before its deadline"
    );
    assert_eq!(owner.running(), 1, "the held cleanup must still be running");
    assert!(worktree.exists(), "the removal is still held");

    // Release through the guard's write end: it is already open, so this
    // never blocks on a reader that has not arrived yet.
    {
        use std::io::Write;
        let _ = _hold_release.release_writer.write_all(b"go\n");
    }

    let real_start = std::time::Instant::now();
    loop {
        if !worktree.exists() && owner.cleanup_running() == 0 {
            break;
        }
        if real_start.elapsed() > Duration::from_secs(15) {
            panic!("released worktree removal did not finish");
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !worktree.exists(),
        "releasing the hold must let the removal finish"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !run_task.is_finished() {
        assert!(
            Instant::now() < deadline,
            "run did not finish after the worktree removal was released"
        );
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
    }
    let result = run_task.await.expect("run join");
    assert!(result.is_ok(), "fn main run failed after stop: {result:?}");
    assert_eq!(owner.cleanup_running(), 0);
    drop(git_hold);
}
