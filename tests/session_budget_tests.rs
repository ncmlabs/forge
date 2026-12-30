// Session cost charged to the shared run budget (#617).
// Scripted drivers and channels only: no network, no real sleeps.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
#[cfg(unix)]
use forge::runtime::adapter_loader::{
    AdapterConfig, OutputFormat, ProgressConfig, PromptDelivery, ResultMappingConfig,
};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
#[cfg(unix)]
use forge::runtime::session_adapter::ConfigDrivenDriver;
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionController, SessionDriver, SessionDriverEvent,
    SessionEvent, SessionListener, SessionManager, SessionRunContext, SessionRunError,
    SessionRuntimeHandle, SessionState, SessionStatus,
};
use forge::runtime::task_owner::RunOwner;
use forge::tracer::{AgentIdentity, Tracer};
use tokio::sync::{mpsc, Notify};

fn text_value(s: &str) -> ConfidentValue {
    ConfidentValue::from_skill(Value::Text(s.to_string()), 0.84)
}

fn agent_result_with_cost(cost: f64) -> ConfidentValue {
    let mut fields = HashMap::new();
    fields.insert("plan".to_string(), text_value("done"));
    fields.insert(
        "confidence".to_string(),
        ConfidentValue::deterministic(Value::Number(0.9)),
    );
    fields.insert(
        "cost_usd".to_string(),
        ConfidentValue::deterministic(Value::Number(cost)),
    );
    ConfidentValue::from_agent_result(fields)
}

fn mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default("mock");
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).unwrap_or_else(|e| panic!("parse failed: {e:?}"))
}

fn new_manager(temp: &tempfile::TempDir) -> Arc<SessionManager> {
    Arc::new(SessionManager::new(default_session_dir(temp.path())))
}

fn capture_events(manager: &Arc<SessionManager>) -> mpsc::UnboundedReceiver<SessionEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let listener: SessionListener = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    manager.add_listener(listener);
    rx
}

async fn wait_event(
    rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
    mut pred: impl FnMut(&SessionEvent) -> bool,
) -> SessionEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for session event")
            .expect("session event channel closed");
        if pred(&event) {
            return event;
        }
    }
}

async fn spawned_session_id(rx: &mut mpsc::UnboundedReceiver<SessionEvent>) -> String {
    match wait_event(rx, |event| matches!(event, SessionEvent::Spawned { .. })).await {
        SessionEvent::Spawned { session_id } => session_id,
        _ => unreachable!(),
    }
}

fn read_persisted_states(temp: &tempfile::TempDir) -> Vec<SessionState> {
    let dir = default_session_dir(temp.path());
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            let contents = fs::read_to_string(path).ok()?;
            serde_json::from_str::<SessionState>(&contents).ok()
        })
        .collect()
}

fn break_sessions_dir(sessions_dir: &Path, backup: &Path) {
    if sessions_dir.is_dir() {
        let _ = fs::remove_dir_all(backup);
        fs::rename(sessions_dir, backup).unwrap();
    }
    fs::write(sessions_dir, b"not a directory").unwrap();
}

fn session_cost_frames(tracer: &Tracer) -> Vec<serde_json::Value> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "session_cost")
        .map(|(_, frame)| frame)
        .collect()
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

static WORKTREE_CWD_LOCK: Mutex<()> = Mutex::new(());
static NEXT_WORKTREE_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempRepo {
    path: PathBuf,
    old_cwd: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn run_git(dir: &Path, args: &[&str]) {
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

impl TempRepo {
    fn new() -> Self {
        let lock = WORKTREE_CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cwd = std::env::current_dir().expect("current directory");
        let id = NEXT_WORKTREE_TEMP.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("forge-617-worktree-{}-{}", std::process::id(), id));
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

struct TestController {
    cancel_requests: AtomicUsize,
    kill_requests: AtomicUsize,
    kill_failures: AtomicUsize,
    cancel_notify: Notify,
    on_cancel: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl TestController {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancel_requests: AtomicUsize::new(0),
            kill_requests: AtomicUsize::new(0),
            kill_failures: AtomicUsize::new(0),
            cancel_notify: Notify::new(),
            on_cancel: Mutex::new(None),
        })
    }

    fn set_on_cancel(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_cancel.lock().unwrap() = Some(Box::new(f));
    }
}

#[async_trait]
impl SessionController for TestController {
    async fn request_cancel(&self) -> Result<(), String> {
        self.cancel_requests.fetch_add(1, Ordering::SeqCst);
        self.cancel_notify.notify_one();
        if let Some(ref f) = *self.on_cancel.lock().unwrap() {
            f();
        }
        Ok(())
    }

    async fn force_kill(&self) -> Result<(), String> {
        self.kill_requests.fetch_add(1, Ordering::SeqCst);
        if self.kill_failures.load(Ordering::SeqCst) > 0 {
            self.kill_failures.fetch_sub(1, Ordering::SeqCst);
            Err("force_kill failed".to_string())
        } else {
            Ok(())
        }
    }
}

struct StartGate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl StartGate {
    fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }
    }
}

struct DriverHub {
    start_calls: AtomicUsize,
    resume_calls: AtomicUsize,
    start_txs: Arc<Mutex<Vec<mpsc::UnboundedSender<SessionDriverEvent>>>>,
    resume_txs: Mutex<Vec<mpsc::UnboundedSender<SessionDriverEvent>>>,
    started: Notify,
    resumed: Notify,
    controller: Arc<TestController>,
}

impl DriverHub {
    fn new(controller: Arc<TestController>) -> Arc<Self> {
        Arc::new(Self {
            start_calls: AtomicUsize::new(0),
            resume_calls: AtomicUsize::new(0),
            start_txs: Arc::new(Mutex::new(Vec::new())),
            resume_txs: Mutex::new(Vec::new()),
            started: Notify::new(),
            resumed: Notify::new(),
            controller,
        })
    }

    fn default_hub() -> Arc<Self> {
        Self::new(TestController::new())
    }

    fn send_start(&self, index: usize, event: SessionDriverEvent) {
        let tx = self.start_txs.lock().unwrap()[index].clone();
        tx.send(event).expect("start event channel open");
    }
}

struct ScriptedDriver {
    hub: Arc<DriverHub>,
    start_events: Vec<SessionDriverEvent>,
    start_error: Option<String>,
    resume_events: Vec<SessionDriverEvent>,
    resume_available: bool,
    gate: Option<StartGate>,
    on_start: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ScriptedDriver {
    fn new(hub: Arc<DriverHub>) -> Self {
        Self {
            hub,
            start_events: Vec::new(),
            start_error: None,
            resume_events: Vec::new(),
            resume_available: false,
            gate: None,
            on_start: None,
        }
    }

    fn with_start(mut self, events: Vec<SessionDriverEvent>) -> Self {
        self.start_events = events;
        self
    }

    fn with_start_error(mut self, error: &str) -> Self {
        self.start_error = Some(error.to_string());
        self
    }

    fn with_resume(mut self, events: Vec<SessionDriverEvent>) -> Self {
        self.resume_available = true;
        self.resume_events = events;
        self
    }

    fn with_gate(mut self, gate: StartGate) -> Self {
        self.gate = Some(gate);
        self
    }

    fn with_on_start(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_start = Some(Arc::new(hook));
        self
    }
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        self.hub.start_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(ref error) = self.start_error {
            return Err(error.clone());
        }
        if let Some(ref gate) = self.gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if let Some(ref hook) = self.on_start {
            hook();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        for event in &self.start_events {
            let _ = tx.send(event.clone());
        }
        self.hub.start_txs.lock().unwrap().push(tx);
        self.hub.started.notify_one();
        Ok(SessionRuntimeHandle {
            external_session_id: Some("external-1".to_string()),
            process_id: Some(42),
            events: rx,
            controller: self.hub.controller.clone(),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        self.hub.resume_calls.fetch_add(1, Ordering::SeqCst);
        if !self.resume_available {
            return Ok(None);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        for event in &self.resume_events {
            let _ = tx.send(event.clone());
        }
        self.hub.resume_txs.lock().unwrap().push(tx);
        self.hub.resumed.notify_one();
        Ok(Some(SessionRuntimeHandle {
            external_session_id: Some("external-resumed".to_string()),
            process_id: Some(43),
            events: rx,
            controller: self.hub.controller.clone(),
        }))
    }
}

fn saved_state(id: &str, agent: &str, status: SessionStatus, cost: f32) -> SessionState {
    let now = chrono::Utc::now();
    SessionState {
        id: id.to_string(),
        config: SessionConfig::new("saved", agent),
        status,
        external_session_id: Some("external-old".to_string()),
        process_id: Some(7),
        started_at: now,
        updated_at: now,
        cost_usd: cost,
        budget_exceeded: false,
        latest_progress: None,
        progress_events: Vec::new(),
        output: None,
        error: None,
        contradiction_summary: None,
    }
}

fn write_saved_state(temp: &tempfile::TempDir, state: &SessionState) -> (PathBuf, Vec<u8>) {
    let dir = default_session_dir(temp.path());
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.json", state.id));
    let bytes = serde_json::to_vec_pretty(state).unwrap();
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

async fn run_scripted(
    config: SessionConfig,
    events: Vec<SessionDriverEvent>,
    tracker: Option<CostTracker>,
    tracer: Option<Tracer>,
    owner: Option<AgentIdentity>,
) -> (
    Result<SessionState, SessionRunError>,
    tempfile::TempDir,
    Arc<SessionManager>,
    Arc<DriverHub>,
) {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_start(events)),
    );
    let mut config = config;
    config.cancel_timeout_secs = 0;
    let context = SessionRunContext::new(owner, tracker, tracer, None);
    let result = manager
        .run_to_completion_owned(config, Vec::new(), context)
        .await;
    (result, temp, manager, hub)
}

fn increment_event(kind: &str, value: f32) -> SessionDriverEvent {
    match kind {
        "progress" => SessionDriverEvent::Progress {
            payload: text_value("progress"),
            cost_delta_usd: value,
        },
        "cost" => SessionDriverEvent::Cost { delta_usd: value },
        _ => unreachable!(),
    }
}

/// Scripted agent that records each interrupt. Perl, because a shell cannot trap
/// a signal that was ignored when it started, as in a background test run.
#[cfg(unix)]
const CANCEL_COUNTING_AGENT: &str = r#"#!/usr/bin/env perl
$SIG{INT} = sub { open(my $f, '>>', '.forge-data/cancel-count'); print $f "cancelled\n"; close($f); };
open(my $r, '>', '.forge-data/script-ready'); close($r);
sleep 1 while 1;
"#;

async fn wait_for_cleanup(owner: &RunOwner) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.cleanup_running() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owner worktree cleanup must finish");
}

fn assert_branch_reusable(branch: &str) {
    forge::runtime::sandbox::create_worktree(branch)
        .expect("the removed worktree must free its branch");
    forge::runtime::sandbox::remove_worktree(branch).expect("probe worktree must be removed");
}

// ── Admission ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn zero_limit_starts_nothing_and_refuses_the_session_expression() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_start(vec![
            SessionDriverEvent::Completed {
                result: text_value("never"),
            },
        ])),
    );
    let tracker = CostTracker::new(Some(0.0), 100);
    let tracer = Tracer::with_capture();
    let context = SessionRunContext::new(None, Some(tracker.clone()), Some(tracer.clone()), None);
    let err = manager
        .run_to_completion_owned(SessionConfig::new("s", "fake"), Vec::new(), context)
        .await
        .expect_err("zero limit must refuse every session");
    assert!(matches!(err, SessionRunError::Budget(_)), "{err:?}");
    assert_eq!(hub.start_calls.load(Ordering::SeqCst), 0);
    assert!(read_persisted_states(&temp).is_empty());
    let budget_events = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "budget_exceeded")
        .count();
    assert_eq!(budget_events, 1);

    let program = parse_program(
        r#"fn main
  result = session "s" agent "fake" prompt "p"
  say result
"#,
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer.clone()))
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker);
    let err = executor
        .run()
        .await
        .expect_err("session expression must surface the budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(hub.start_calls.load(Ordering::SeqCst), 0);
    assert!(executor.outputs().is_empty());
    assert!(read_persisted_states(&temp).is_empty());
}

#[tokio::test]
async fn zero_limit_resume_refuses_without_touching_or_marking_failed() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let state = saved_state("resume-zero", "fake", SessionStatus::Running, 0.25);
    let (path, bytes) = write_saved_state(&temp, &state);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_resume(vec![
            SessionDriverEvent::Completed {
                result: text_value("resumed"),
            },
        ])),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(0.0), 100);
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(None, Some(tracker), None, None))
        .await;
    assert!(resumed.is_empty());
    assert_eq!(hub.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "saved file must not change"
    );
    assert_eq!(manager.status("resume-zero"), None);
    let err = manager.cancel("resume-zero").unwrap_err();
    assert!(err.contains("unknown session id"), "{err}");
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "cancel must not change the saved file"
    );
    match wait_event(&mut events, |event| {
        matches!(event, SessionEvent::ResumeFailed { .. })
    })
    .await
    {
        SessionEvent::ResumeFailed { error, .. } => {
            assert!(error.contains("budget exceeded"), "{error}");
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn used_up_limit_starts_nothing_and_refuses_resume_byte_for_byte() {
    let tracker = CostTracker::new(Some(1.0), 100);
    tracker.record_usage(0, 0, 1.0).unwrap_err();
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_start(vec![
            SessionDriverEvent::Completed {
                result: text_value("never"),
            },
        ])),
    );
    let tracer = Tracer::with_capture();
    let context = SessionRunContext::new(None, Some(tracker.clone()), Some(tracer.clone()), None);
    let err = manager
        .run_to_completion_owned(SessionConfig::new("s", "fake"), Vec::new(), context)
        .await
        .expect_err("exhausted limit must refuse every session");
    assert!(matches!(err, SessionRunError::Budget(_)), "{err:?}");
    assert_eq!(hub.start_calls.load(Ordering::SeqCst), 0);
    assert!(read_persisted_states(&temp).is_empty());

    let state = saved_state("resume-spent", "fake", SessionStatus::Running, 0.25);
    let (path, bytes) = write_saved_state(&temp, &state);
    let mut events = capture_events(&manager);
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(None, Some(tracker), None, None))
        .await;
    assert!(resumed.is_empty());
    assert_eq!(hub.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "saved file must not change"
    );
    assert_eq!(manager.status("resume-spent"), None);
    let err = manager.cancel("resume-spent").unwrap_err();
    assert!(err.contains("unknown session id"), "{err}");
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "cancel must not change the saved file"
    );
    match wait_event(&mut events, |event| {
        matches!(event, SessionEvent::ResumeFailed { .. })
    })
    .await
    {
        SessionEvent::ResumeFailed { error, .. } => {
            assert!(error.contains("budget exceeded"), "{error}");
        }
        _ => unreachable!(),
    }
}

// ── Session worktree lifetime ───────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn dropped_session_expression_leaves_worktree_while_session_runs() {
    let repo = TempRepo::new();
    let branch = "feature/617-dropped-session";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager)
        .with_run_owner(owner.clone());

    let outcome = tokio::time::timeout(Duration::from_millis(1), executor.run()).await;

    assert!(
        outcome.is_err(),
        "the session wait must be dropped by timeout"
    );
    while owner.cleanup_running() > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(hub.start_calls.load(Ordering::SeqCst), 1);
    assert!(
        worktree.exists(),
        "a dropped expression deleted the live session's worktree: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn session_budget_error_removes_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/617-budget-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(1.0),
            }]),
        ),
    );
    let tracker = CostTracker::new(Some(1.0), 100);
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager)
        .with_cost_tracker(tracker);

    let err = executor
        .run()
        .await
        .expect_err("a session ending in the budget error must fail the expression");

    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert!(
        !worktree.exists(),
        "a session that ended with the budget error left its worktree behind: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn completed_session_removes_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/763-completed-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start(vec![SessionDriverEvent::Completed {
                result: text_value("done"),
            }]),
        ),
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager);

    executor
        .run()
        .await
        .expect("a completed session must finish the expression");

    assert!(
        !worktree.exists(),
        "a completed session kept its worktree behind: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn failed_kill_keeps_worktree_of_live_session() {
    let repo = TempRepo::new();
    let branch = "feature/763-live-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = TestController::new();
    controller.kill_failures.store(1, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    let sessions_dir_hook = sessions_dir.clone();
    let backup_hook = backup.clone();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_on_start(move || break_sessions_dir(&sessions_dir_hook, &backup_hook)),
        ),
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager);

    let err = executor
        .run()
        .await
        .expect_err("saving failure must fail the session expression");

    assert!(matches!(err, RuntimeError::FlowError(_)), "{err:?}");
    assert_eq!(controller.kill_requests.load(Ordering::SeqCst), 1);
    assert!(
        worktree.exists(),
        "the worktree of a still-live session was removed: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn failed_session_with_failing_progress_hook_returns_session_error_and_removes_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/775-failed-progress-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"task probe
  gives Number
  do
    say "HOOK EVALUATED"
    give 1 / 0

task review
  gives Text
  do
    result = session "s" agent "fake" prompt "p" isolate worktree "{branch}" on progress -> emit SessionProgress(probe())
    give result

fn main
  say review()
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start(vec![
            SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.0,
            },
            SessionDriverEvent::Failed {
                error: "adapter failed".to_string(),
            },
        ])),
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager);

    let err = executor
        .run()
        .await
        .expect_err("a failed session must fail its expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "adapter failed"),
        "{err:?}"
    );
    assert!(
        executor
            .outputs()
            .iter()
            .any(|line| line.contains("HOOK EVALUATED")),
        "the progress hook must have run and failed: {:?}",
        executor.outputs()
    );
    assert!(
        !worktree.exists(),
        "a failed session with a failing hook left its worktree behind: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn run_budget_with_queued_progress_skips_hook_and_is_not_caught_by_try_or() {
    let program = parse_program(
        r#"task probe
  gives Number
  do
    say "HOOK EVALUATED"
    give 1 / 0

task review
  gives Text
  do
    result = try session "s" agent "fake" prompt "p" on progress -> emit SessionProgress(probe()) or "fallback"
    give result

fn main
  say review()
"#,
    );
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start(vec![
            SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.25,
            },
            SessionDriverEvent::Completed {
                result: text_value("done"),
            },
        ])),
    );
    let tracker = CostTracker::new(Some(0.25), 100);
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager)
        .with_cost_tracker(tracker);

    let err = executor
        .run()
        .await
        .expect_err("try ... or must not catch a run budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert!(
        executor.outputs().is_empty(),
        "the hook must not be evaluated after the run budget: {:?}",
        executor.outputs()
    );
}

#[tokio::test]
async fn done_session_with_failing_complete_hook_returns_hook_error_and_removes_worktree() {
    let repo = TempRepo::new();
    let branch = "feature/775-complete-hook-worktree";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}" on complete -> emit SessionDone(1 / 0)
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start(vec![SessionDriverEvent::Completed {
                result: text_value("done"),
            }]),
        ),
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_session_manager(manager);

    let err = executor
        .run()
        .await
        .expect_err("a failing completion hook must fail the expression");
    assert!(matches!(err, RuntimeError::DivisionByZero), "{err:?}");
    assert!(
        !worktree.exists(),
        "a done session with a failing hook left its worktree behind: {}",
        worktree.display()
    );
}

// Guards: #753 — a failed progress hook while the session runs keeps the
// worktree until the terminal event, then removes it and frees the branch.
#[tokio::test]
async fn failing_progress_hook_keeps_worktree_until_session_ends_and_frees_branch() {
    let repo = TempRepo::new();
    let branch = "feature/753-progress-hook";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}" on progress -> emit SessionProgress(it)
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut events = capture_events(&manager);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub.clone()).with_start(vec![SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.0,
            }]),
        ),
    );
    let owner = RunOwner::new();
    // No event bus: the progress hook's emit fails while the session runs.
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager.clone())
        .with_run_owner(owner.clone());

    let err = executor
        .run()
        .await
        .expect_err("a failing progress hook must fail the run");
    assert!(matches!(err, RuntimeError::Unsupported(_)), "{err:?}");

    let id = spawned_session_id(&mut events).await;
    assert_eq!(manager.status(&id), Some(SessionStatus::Running));
    assert!(
        worktree.exists(),
        "a failing progress hook deleted the live session's worktree: {}",
        worktree.display()
    );

    hub.send_start(
        0,
        SessionDriverEvent::Completed {
            result: text_value("done"),
        },
    );
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                session_id,
                status: SessionStatus::Done,
            } if session_id == &id
        )
    })
    .await;
    wait_for_cleanup(&owner).await;
    assert!(
        !worktree.exists(),
        "the worktree stayed after the session ended: {}",
        worktree.display()
    );
    assert_branch_reusable(branch);
}

// Guards: #753 — dropping the session expression while the session runs keeps
// the worktree until the terminal event, then removes it and frees the branch.
#[tokio::test]
async fn dropped_expression_removes_worktree_after_session_ends_and_frees_branch() {
    let repo = TempRepo::new();
    let branch = "feature/753-dropped-session";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut events = capture_events(&manager);
    let hub = DriverHub::default_hub();
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager.clone())
        .with_run_owner(owner.clone());
    let mut run = Box::pin(executor.run());
    {
        let running = async {
            wait_event(&mut events, |event| {
                matches!(
                    event,
                    SessionEvent::StateChanged {
                        status: SessionStatus::Running,
                        ..
                    }
                )
            })
            .await;
        };
        tokio::pin!(running);
        tokio::select! {
            _ = &mut running => {}
            result = &mut run => panic!("the run ended before the session started: {result:?}"),
        }
    }
    assert_eq!(hub.start_calls.load(Ordering::SeqCst), 1);
    drop(run);
    assert!(
        worktree.exists(),
        "dropping the expression deleted the live session's worktree: {}",
        worktree.display()
    );

    hub.send_start(
        0,
        SessionDriverEvent::Completed {
            result: text_value("done"),
        },
    );
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Done,
                ..
            }
        )
    })
    .await;
    wait_for_cleanup(&owner).await;
    assert!(
        !worktree.exists(),
        "the worktree stayed after the dropped expression's session ended: {}",
        worktree.display()
    );
    assert_branch_reusable(branch);
}

// Guards: #753 — the worktree is gone when the expression returns, so the next
// session can use the same branch at once, also with a run owner.
#[tokio::test]
async fn next_session_reuses_the_branch_directly() {
    let _repo = TempRepo::new();
    let program = parse_program(
        r#"fn main
  a = session "one" agent "fake" prompt "p" isolate worktree "feature/753-reuse"
  b = session "two" agent "fake" prompt "p" isolate worktree "feature/753-reuse"
"#,
    );
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(DriverHub::default_hub()).with_start(vec![
                SessionDriverEvent::Completed {
                    result: text_value("done"),
                },
            ]),
        ),
    );
    TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager)
        .with_run_owner(RunOwner::new())
        .run()
        .await
        .expect("the second session must find the branch free");
}

// Guards: #753 — a failed start removes the worktree and frees the branch.
#[tokio::test]
async fn failed_session_start_removes_worktree_and_frees_branch() {
    let repo = TempRepo::new();
    let branch = "feature/753-failed-start";
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}"
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_error("start failed")),
    );
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager)
        .with_run_owner(owner.clone());

    let err = executor
        .run()
        .await
        .expect_err("a failed start must fail the session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "start failed"),
        "{err:?}"
    );
    wait_for_cleanup(&owner).await;
    assert!(
        !worktree.exists(),
        "a failed start left its worktree behind: {}",
        worktree.display()
    );
    assert_branch_reusable(branch);
}

// Guards: #753 — an `on complete` hook can read the worktree before it is
// removed, and the worktree is gone once the run finishes.
#[tokio::test]
async fn on_complete_hook_reads_worktree_before_removal() {
    let repo = TempRepo::new();
    let branch = "feature/753-hook-read";
    let slug = forge::runtime::sandbox::branch_slug(branch);
    let worktree = repo
        .path
        .join(forge::runtime::sandbox::worktree_path(branch));
    assert!(!worktree.exists(), "worktree must not exist before the run");
    let program = parse_program(&format!(
        r#"fn main
  result = session "s" agent "fake" prompt "p" isolate worktree "{branch}" on complete -> emit SessionDone(file.read(".forge-data/worktrees/{slug}/seed.txt"))
  say result
"#
    ));
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start(vec![SessionDriverEvent::Completed {
                result: text_value("done"),
            }]),
        ),
    );
    let bus = EventBus::new_shared(None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_event_bus(bus)
        .with_session_manager(manager);

    executor.run().await.expect("the hook reads the worktree");

    let event = tokio::time::timeout(Duration::from_secs(2), hook_rx.recv())
        .await
        .expect("completion hook event")
        .expect("hook event channel");
    assert!(
        event.args[0].value.to_string().contains("seed"),
        "the on complete hook could not read the worktree: {:?}",
        event.args
    );
    assert!(
        !worktree.exists(),
        "the worktree stayed after the hooks finished: {}",
        worktree.display()
    );
}

#[tokio::test]
async fn failed_session_hook_paid_call_budget_error_wins_over_session_error_and_is_uncatchable() {
    let program = parse_program(
        r#"task review
  gives Text
  do
    result = try session "s" agent "fake" prompt "p" on progress -> emit SessionProgress(reason "paid call") or "fallback"
    give result

fn main
  say review()
"#,
    );
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start(vec![
            SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.0,
            },
            SessionDriverEvent::Failed {
                error: "adapter failed".to_string(),
            },
        ])),
    );
    let mock = MockProvider::new("mock")
        .with_default("paid response")
        .with_cost(Some(1.0), Some(1.0));
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(mock));
    let tracker = CostTracker::new(Some(0.000001), 100);
    let executor = TaskExecutor::new(program, Arc::new(registry), Some(Tracer::with_capture()))
        .with_session_manager(manager)
        .with_cost_tracker(tracker);

    let err = executor
        .run()
        .await
        .expect_err("an uncatchable hook budget error must fail the expression");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert!(executor.outputs().is_empty(), "{:?}", executor.outputs());
}

// ── Cost accounting ─────────────────────────────────────────────────────────

#[tokio::test]
async fn increments_equal_lower_and_higher_final_totals_charge_once() {
    // Equal final total: 0.12_f32 differs from 0.12_f64, but no ghost charge.
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("s", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.12,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.12),
            },
        ],
        Some(tracker.clone()),
        Some(tracer.clone()),
        None,
    )
    .await;
    let state = result.unwrap();
    assert_eq!(state.status, SessionStatus::Done);
    assert_eq!(state.cost_usd, 0.12_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.12_f32);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.12_f32
    );

    // Lower final total keeps the accumulated cost and charges nothing more.
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("s", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.3,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.2),
            },
        ],
        Some(tracker.clone()),
        Some(tracer.clone()),
        None,
    )
    .await;
    let state = result.unwrap();
    assert_eq!(state.cost_usd, 0.3_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.3_f32);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.3_f32
    );

    // Higher final total charges only the excess.
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("s", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.25,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.75),
            },
        ],
        Some(tracker.clone()),
        Some(tracer.clone()),
        None,
    )
    .await;
    let state = result.unwrap();
    assert_eq!(state.cost_usd, 0.75_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.75_f32);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames[0]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.25_f32
    );
    assert_eq!(
        frames[1]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.5_f32
    );
}

#[tokio::test]
async fn session_cost_rows_are_owned_or_outside_agent_without_llm_rows() {
    let owner = AgentIdentity::new("worker");
    let owned_tracer = Tracer::with_capture();
    let tracker = CostTracker::new(Some(10.0), 100);
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("owned", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.25,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.25),
            },
        ],
        Some(tracker),
        Some(owned_tracer.clone()),
        Some(owner.clone()),
    )
    .await;
    result.unwrap();
    let snapshot = owned_tracer.stats().snapshot();
    let row = snapshot
        .by_agent
        .iter()
        .find(|row| row.identity == owner)
        .expect("owned session row");
    assert_eq!(row.bucket.cost_usd, 0.25);
    assert_eq!(row.bucket.llm_calls, 0);
    assert_eq!(row.bucket.tokens_in, 0);
    assert_eq!(row.bucket.tokens_out, 0);
    assert!(row.bucket.confidences.is_empty());
    assert_eq!(snapshot.outside_agent.cost_usd, 0.0);
    let frame = &session_cost_frames(&owned_tracer)[0];
    assert_eq!(frame["agent"], "worker");
    assert_eq!(frame["instance_id"], owner.instance_id.to_string());
    assert!(frame.get("confidence").is_none());

    let unowned_tracer = Tracer::with_capture();
    let tracker = CostTracker::new(Some(10.0), 100);
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("unowned", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.5,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.5),
            },
        ],
        Some(tracker),
        Some(unowned_tracer.clone()),
        None,
    )
    .await;
    result.unwrap();
    let snapshot = unowned_tracer.stats().snapshot();
    assert!(snapshot.by_agent.is_empty());
    assert_eq!(snapshot.outside_agent.cost_usd, 0.5);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
    assert_eq!(snapshot.outside_agent.tokens_in, 0);
    assert_eq!(snapshot.outside_agent.tokens_out, 0);
    assert!(snapshot.outside_agent.confidences.is_empty());
    assert_eq!(snapshot.total().cost_usd, 0.5);
    assert_eq!(snapshot.total().llm_calls, 0);
    let frame = &session_cost_frames(&unowned_tracer)[0];
    assert!(frame.get("agent").is_none());
    assert_eq!(frame["cost_delta_usd"].as_f64().unwrap() as f32, 0.5_f32);
}

#[tokio::test]
async fn completion_exactly_at_limit_fails_without_output_hook_or_completed_event() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = try review() or "fallback"
  say result
"#;
    let program = parse_program(src);
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_start(vec![
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.5),
            },
        ])),
    );
    let tracker = CostTracker::new(Some(0.5), 100);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let mut events = capture_events(&manager);
    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer))
        .with_event_bus(bus)
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker.clone());
    let err = executor
        .run()
        .await
        .expect_err("try ... or must not catch a budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert!(executor.outputs().is_empty());
    assert!(hook_rx.try_recv().is_err(), "completion hook must not run");

    let mut saw_completed = false;
    let mut saw_failed = false;
    while let Ok(event) = events.try_recv() {
        match event {
            SessionEvent::Completed { .. } => saw_completed = true,
            SessionEvent::Failed { error, .. } => {
                assert!(error.contains("budget exceeded"), "{error}");
                saw_failed = true;
            }
            _ => {}
        }
    }
    assert!(!saw_completed, "Failed session must not emit Completed");
    assert!(saw_failed);

    let states = read_persisted_states(&temp);
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].status, SessionStatus::Failed);
    assert!(states[0].output.is_none());
    assert!(states[0]
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("budget exceeded"));
    assert_eq!(tracker.summary().total_cost_usd, 0.5);
}

#[tokio::test]
async fn llm_call_exhausting_budget_cancels_running_session_once() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = TestController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("running", "fake");
    config.cancel_timeout_secs = 0;
    let tracker = CostTracker::new(Some(1.0), 100);
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let context = SessionRunContext::new(
        None,
        Some(tracker.clone()),
        Some(tracer),
        Some(owner.clone()),
    );
    let manager_for_run = manager.clone();
    let task = tokio::spawn(async move {
        manager_for_run
            .run_to_completion_owned(config, Vec::new(), context)
            .await
    });
    let id = spawned_session_id(&mut events).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Running,
                ..
            }
        )
    })
    .await;

    tracker.record_usage(0, 0, 1.0).unwrap_err();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), controller.cancel_notify.notified())
        .await
        .expect("session cancel");
    while owner.cleanup_running() > 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
    let state = manager.session_state(&id).unwrap();
    assert_ne!(state.status, SessionStatus::Done);
    assert_eq!(state.status, SessionStatus::Cancelled);
}

#[test]
fn run_stop_cancels_live_session_when_budget_used_up_without_awaits() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let temp = tempfile::tempdir().unwrap();
        let manager = new_manager(&temp);
        let controller = TestController::new();
        let hub = DriverHub::new(controller.clone());
        manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
        let mut events = capture_events(&manager);
        let mut config = SessionConfig::new("owned", "fake");
        config.cancel_timeout_secs = 0;
        let tracker = CostTracker::new(Some(1.0), 100);
        let owner = RunOwner::new();
        let context = SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(Tracer::with_capture()),
            Some(owner.clone()),
        );
        let manager_for_run = manager.clone();
        let run_task = tokio::spawn(async move {
            manager_for_run
                .run_to_completion_owned(config, Vec::new(), context)
                .await
        });
        let id = spawned_session_id(&mut events).await;
        wait_event(&mut events, |event| {
            matches!(
                event,
                SessionEvent::StateChanged {
                    status: SessionStatus::Running,
                    ..
                }
            )
        })
        .await;

        tracker.record_usage(0, 0, 1.0).unwrap_err();
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(3)).await;

        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
        assert_eq!(outstanding, 0);
        let result = run_task.await.unwrap();
        assert!(
            matches!(result, Err(SessionRunError::Budget(_))),
            "{result:?}"
        );
        let state = manager.session_state(&id).unwrap();
        assert_ne!(state.status, SessionStatus::Done);
    });
}

#[test]
fn run_stop_without_budget_exhaustion_does_not_cancel_or_wait() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let temp = tempfile::tempdir().unwrap();
        let manager = new_manager(&temp);
        let controller = TestController::new();
        let hub = DriverHub::new(controller.clone());
        manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
        let mut events = capture_events(&manager);
        let config = SessionConfig::new("owned", "fake");
        let tracker = CostTracker::new(Some(1.0), 100);
        let owner = RunOwner::new();
        let context = SessionRunContext::new(
            None,
            Some(tracker),
            Some(Tracer::with_capture()),
            Some(owner.clone()),
        );
        let manager_for_run = manager.clone();
        let _run_task = tokio::spawn(async move {
            manager_for_run
                .run_to_completion_owned(config, Vec::new(), context)
                .await
        });
        let _id = spawned_session_id(&mut events).await;
        wait_event(&mut events, |event| {
            matches!(
                event,
                SessionEvent::StateChanged {
                    status: SessionStatus::Running,
                    ..
                }
            )
        })
        .await;

        let start = tokio::time::Instant::now();
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(3)).await;

        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 0);
        assert_eq!(outstanding, 0);
        assert_eq!(tokio::time::Instant::now(), start);
    });
}

#[tokio::test]
async fn llm_call_exhausting_budget_while_driver_is_starting_cancels_once() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = TestController::new();
    let hub = DriverHub::new(controller.clone());
    let gate = StartGate::new();
    let entered = gate.entered.clone();
    let release = gate.release.clone();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_gate(gate)),
    );
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("starting", "fake");
    config.cancel_timeout_secs = 0;
    let tracker = CostTracker::new(Some(1.0), 100);
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let context = SessionRunContext::new(
        None,
        Some(tracker.clone()),
        Some(tracer),
        Some(owner.clone()),
    );
    let manager_for_run = manager.clone();
    let task = tokio::spawn(async move {
        manager_for_run
            .run_to_completion_owned(config, Vec::new(), context)
            .await
    });
    let id = spawned_session_id(&mut events).await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("driver start entered");

    tracker.record_usage(0, 0, 1.0).unwrap_err();
    release.notify_one();

    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), controller.cancel_notify.notified())
        .await
        .expect("session cancel");
    while owner.cleanup_running() > 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
    let state = manager.session_state(&id).unwrap();
    assert_ne!(state.status, SessionStatus::Done);
}

#[tokio::test]
async fn killed_session_reporting_success_does_not_end_done() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = TestController::new();
    let hub = DriverHub::new(controller.clone());
    let txs = hub.start_txs.clone();
    controller.set_on_cancel(move || {
        if let Some(tx) = txs.lock().unwrap().last() {
            let _ = tx.send(SessionDriverEvent::Completed {
                result: text_value("success without cost"),
            });
        }
    });
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("killed", "fake");
    config.cancel_timeout_secs = 0;
    let tracker = CostTracker::new(Some(1.0), 100);
    let tracer = Tracer::with_capture();
    let context = SessionRunContext::new(None, Some(tracker.clone()), Some(tracer), None);
    let manager_for_run = manager.clone();
    let task = tokio::spawn(async move {
        manager_for_run
            .run_to_completion_owned(config, Vec::new(), context)
            .await
    });
    let id = spawned_session_id(&mut events).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Running,
                ..
            }
        )
    })
    .await;
    tracker.record_usage(0, 0, 1.0).unwrap_err();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    let state = manager.session_state(&id).unwrap();
    assert_ne!(state.status, SessionStatus::Done);
    assert!(matches!(
        state.status,
        SessionStatus::Failed | SessionStatus::Cancelled
    ));
    assert!(state.output.is_none());
}

#[tokio::test]
async fn completion_after_cancel_charges_once_and_stays_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::default_hub();
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("late", "fake");
    config.cancel_timeout_secs = 0;
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let context = SessionRunContext::new(None, Some(tracker.clone()), Some(tracer.clone()), None);
    let manager_for_run = manager.clone();
    let task = tokio::spawn(async move {
        manager_for_run
            .run_to_completion_owned(config, Vec::new(), context)
            .await
    });
    let id = spawned_session_id(&mut events).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Running,
                ..
            }
        )
    })
    .await;
    hub.send_start(
        0,
        SessionDriverEvent::Progress {
            payload: text_value("p"),
            cost_delta_usd: 0.25,
        },
    );
    wait_event(&mut events, |event| {
        matches!(event, SessionEvent::BudgetUpdated { total_cost_usd, .. } if (*total_cost_usd - 0.25).abs() < 1e-6)
    })
    .await;

    manager.cancel(&id).unwrap();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Other(ref message)) if message == "session cancelled"),
        "{result:?}"
    );

    hub.send_start(
        0,
        SessionDriverEvent::Completed {
            result: agent_result_with_cost(0.5),
        },
    );
    wait_event(&mut events, |event| {
        matches!(event, SessionEvent::BudgetUpdated { total_cost_usd, .. } if (*total_cost_usd - 0.5).abs() < 1e-6)
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.cost_usd, 0.5_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.5_f32);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames[0]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.25_f32
    );
    assert_eq!(
        frames[1]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.25_f32
    );
}

#[tokio::test]
async fn two_runs_sharing_one_manager_charge_and_cancel_their_own_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller_a = TestController::new();
    let controller_b = TestController::new();
    let hub_a = DriverHub::new(controller_a.clone());
    let hub_b = DriverHub::new(controller_b.clone());
    manager.register_driver("fake-a", Arc::new(ScriptedDriver::new(hub_a.clone())));
    manager.register_driver("fake-b", Arc::new(ScriptedDriver::new(hub_b.clone())));
    let mut events = capture_events(&manager);

    let tracker_a = CostTracker::new(Some(1.0), 100);
    let tracker_b = CostTracker::new(Some(1.0), 100);
    let tracer_a = Tracer::with_capture();
    let tracer_b = Tracer::with_capture();
    let mut config_a = SessionConfig::new("a", "fake-a");
    config_a.cancel_timeout_secs = 0;
    let mut config_b = SessionConfig::new("b", "fake-b");
    config_b.cancel_timeout_secs = 0;

    let manager_a = manager.clone();
    let tracker_a_run = tracker_a.clone();
    let tracer_a_run = tracer_a.clone();
    let task_a = tokio::spawn(async move {
        manager_a
            .run_to_completion_owned(
                config_a,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_a_run), Some(tracer_a_run), None),
            )
            .await
    });
    let manager_b = manager.clone();
    let tracker_b_run = tracker_b.clone();
    let tracer_b_run = tracer_b.clone();
    let task_b = tokio::spawn(async move {
        manager_b
            .run_to_completion_owned(
                config_b,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_b_run), Some(tracer_b_run), None),
            )
            .await
    });
    let id_a = spawned_session_id(&mut events).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Running,
                ..
            }
        )
    })
    .await;
    let id_b = spawned_session_id(&mut events).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            SessionEvent::StateChanged {
                status: SessionStatus::Running,
                ..
            }
        )
    })
    .await;

    hub_a.send_start(
        0,
        SessionDriverEvent::Progress {
            payload: text_value("a"),
            cost_delta_usd: 0.25,
        },
    );
    hub_b.send_start(
        0,
        SessionDriverEvent::Progress {
            payload: text_value("b"),
            cost_delta_usd: 0.3,
        },
    );
    wait_event(&mut events, |event| {
        matches!(event, SessionEvent::BudgetUpdated { total_cost_usd, .. } if (*total_cost_usd - 0.25).abs() < 1e-6)
    })
    .await;
    wait_event(&mut events, |event| {
        matches!(event, SessionEvent::BudgetUpdated { total_cost_usd, .. } if (*total_cost_usd - 0.3).abs() < 1e-6)
    })
    .await;

    // Each session charged its own run's tracker and tracer row.
    let tracker_a_for_exhaust = tracker_a.clone();
    tracker_a_for_exhaust.record_usage(0, 0, 1.0).unwrap_err();
    let result_a = task_a.await.unwrap();
    assert!(
        matches!(result_a, Err(SessionRunError::Budget(_))),
        "{result_a:?}"
    );
    assert_eq!(controller_a.cancel_requests.load(Ordering::SeqCst), 1);
    assert_eq!(controller_b.cancel_requests.load(Ordering::SeqCst), 0);

    let state_b = manager.session_state(&id_b).unwrap();
    assert_eq!(state_b.status, SessionStatus::Running);
    hub_b.send_start(
        0,
        SessionDriverEvent::Completed {
            result: agent_result_with_cost(0.3),
        },
    );
    let result_b = task_b.await.unwrap();
    assert!(
        matches!(result_b, Ok(ref state) if state.status == SessionStatus::Done),
        "{result_b:?}"
    );
    let state_a = manager.session_state(&id_a).unwrap();
    assert_ne!(state_a.status, SessionStatus::Done);
    assert_close(tracker_a.summary().total_cost_usd, 1.25);
    assert_close(tracker_b.summary().total_cost_usd, 0.3);
    assert!(
        (tracer_a.stats().snapshot().outside_agent.cost_usd - 0.25).abs() < 1e-6,
        "{}",
        tracer_a.stats().snapshot().outside_agent.cost_usd
    );
    assert!(
        (tracer_b.stats().snapshot().outside_agent.cost_usd - 0.3).abs() < 1e-6,
        "{}",
        tracer_b.stats().snapshot().outside_agent.cost_usd
    );
}

// ── Invalid costs ───────────────────────────────────────────────────────────

#[tokio::test]
async fn invalid_increment_costs_fail_closed_with_limit_and_do_not_store_cost() {
    for kind in ["progress", "cost"] {
        for value in [-0.5_f32, f32::NAN, f32::INFINITY] {
            let tracker = CostTracker::new(Some(1.0), 100);
            let tracer = Tracer::with_capture();
            let (result, temp, _manager, _hub) = run_scripted(
                SessionConfig::new("invalid", "fake"),
                vec![
                    increment_event(kind, value),
                    SessionDriverEvent::Completed {
                        result: agent_result_with_cost(0.0),
                    },
                ],
                Some(tracker.clone()),
                Some(tracer.clone()),
                None,
            )
            .await;
            let err = result.expect_err("broken increment must fail closed under a limit");
            assert!(
                matches!(err, SessionRunError::Budget(_)),
                "{kind} {value}: {err:?}"
            );
            let states = read_persisted_states(&temp);
            assert_eq!(states.len(), 1);
            assert_eq!(states[0].cost_usd, 0.0);
            assert!(states[0].cost_usd.is_finite());
            assert_eq!(tracker.summary().total_cost_usd, 0.0);
            assert!(session_cost_frames(&tracer).is_empty());
            let budget_events = tracer
                .captured_log()
                .into_iter()
                .filter(|(name, _)| name == "budget_exceeded")
                .count();
            assert_eq!(budget_events, 1, "{kind} {value}");
        }
    }
}

#[tokio::test]
async fn invalid_increment_costs_without_limit_are_ignored_and_stay_readable() {
    for kind in ["progress", "cost"] {
        for value in [-0.5_f32, f32::NAN, f32::INFINITY] {
            let tracker = CostTracker::new(None, 100);
            let tracer = Tracer::with_capture();
            let (result, temp, _manager, _hub) = run_scripted(
                SessionConfig::new("invalid", "fake"),
                vec![
                    increment_event(kind, value),
                    SessionDriverEvent::Completed {
                        result: agent_result_with_cost(0.0),
                    },
                ],
                Some(tracker.clone()),
                Some(tracer.clone()),
                None,
            )
            .await;
            let state = result.expect("no limit keeps the session running");
            assert_eq!(state.status, SessionStatus::Done);
            assert_eq!(state.cost_usd, 0.0);
            assert_eq!(tracker.summary().total_cost_usd, 0.0);
            assert!(session_cost_frames(&tracer).is_empty());
            let states = read_persisted_states(&temp);
            assert_eq!(states.len(), 1);
            assert_eq!(states[0].cost_usd, 0.0);
            assert!(states[0].cost_usd.is_finite());
        }
    }
}

#[tokio::test]
async fn invalid_final_total_fails_closed_with_limit() {
    for value in [-1e-100_f64, -0.5_f64, f64::NAN, f64::INFINITY] {
        let tracker = CostTracker::new(Some(1.0), 100);
        let tracer = Tracer::with_capture();
        let (result, temp, _manager, _hub) = run_scripted(
            SessionConfig::new("invalid-final", "fake"),
            vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(value),
            }],
            Some(tracker.clone()),
            Some(tracer.clone()),
            None,
        )
        .await;
        let err = result.expect_err("broken final total must fail closed under a limit");
        assert!(
            matches!(err, SessionRunError::Budget(_)),
            "{value}: {err:?}"
        );
        let state = &read_persisted_states(&temp)[0];
        assert_eq!(state.status, SessionStatus::Failed);
        assert!(state.output.is_none());
        assert_eq!(state.cost_usd, 0.0);
        assert_eq!(tracker.summary().total_cost_usd, 0.0);
        assert!(session_cost_frames(&tracer).is_empty());
        let budget_events = tracer
            .captured_log()
            .into_iter()
            .filter(|(name, _)| name == "budget_exceeded")
            .count();
        assert_eq!(budget_events, 1, "{value}");
    }
}

#[tokio::test]
async fn invalid_final_total_without_limit_stays_finite_and_readable() {
    for value in [-1e-100_f64, -0.5_f64, f64::NAN, f64::INFINITY] {
        let tracker = CostTracker::new(None, 100);
        let tracer = Tracer::with_capture();
        let (result, temp, _manager, _hub) = run_scripted(
            SessionConfig::new("invalid-final", "fake"),
            vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(value),
            }],
            Some(tracker.clone()),
            Some(tracer.clone()),
            None,
        )
        .await;
        let state = result.expect("no limit keeps the session completing");
        assert_eq!(state.status, SessionStatus::Done);
        assert_eq!(state.cost_usd, 0.0);
        assert_eq!(tracker.summary().total_cost_usd, 0.0);
        assert!(session_cost_frames(&tracer).is_empty());
        let output = state.output.expect("done output");
        let Value::Record(fields) = output.value else {
            panic!("expected record output");
        };
        let Value::Number(cost) = fields["cost_usd"].value else {
            panic!("expected number cost");
        };
        assert_eq!(cost, 0.0);
        let states = read_persisted_states(&temp);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].cost_usd, 0.0);
    }
}

// ── Resume ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn resumed_session_charges_only_new_cost_under_outside_agent() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let saved = saved_state("resume-new", "fake", SessionStatus::Running, 0.25);
    let (_path, _original) = write_saved_state(&temp, &saved);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_resume(vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.25,
            },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.5),
            },
        ])),
    );
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(tracer.clone()),
            None,
        ))
        .await;
    assert_eq!(resumed, vec!["resume-new".to_string()]);
    assert_eq!(hub.resume_calls.load(Ordering::SeqCst), 1);
    let state = manager.wait("resume-new").await.unwrap();
    assert_eq!(state.status, SessionStatus::Done);
    assert_eq!(state.cost_usd, 0.5_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.25_f32);
    let snapshot = tracer.stats().snapshot();
    assert!(snapshot.by_agent.is_empty());
    assert_eq!(snapshot.outside_agent.cost_usd, 0.25);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0]["cost_delta_usd"].as_f64().unwrap() as f32,
        0.25_f32
    );
}

// Guards: #753 — a run ending after the budget is used up cancels a resumed
// session through the shared run owner, exactly once.
#[tokio::test]
async fn run_end_after_budget_used_up_cancels_resumed_session_once() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-stop", "fake", SessionStatus::Running, 0.0);
    saved.config.cancel_timeout_secs = 0;
    write_saved_state(&temp, &saved);
    let controller = TestController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_resume(Vec::new())),
    );
    let tracker = CostTracker::new(Some(1.0), 100);
    let owner = RunOwner::new();
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(Tracer::with_capture()),
            Some(owner.clone()),
        ))
        .await;
    assert_eq!(resumed, vec!["resume-stop".to_string()]);

    let program = parse_program(
        r#"fn main
  result = session "next" agent "fake" prompt "p"
  say result
"#,
    );
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker.clone())
        .with_run_owner(owner.clone());
    tracker.record_usage(0, 0, 1.0).unwrap_err();

    let err = executor
        .run()
        .await
        .expect_err("the next session admission must fail after the budget is used up");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );

    assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager.status("resume-stop"),
        Some(SessionStatus::Cancelled)
    );
}

// Guards: #753 — a normal run end leaves a resumed session running.
#[tokio::test]
async fn normal_run_end_leaves_resumed_session_running() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-normal", "fake", SessionStatus::Running, 0.0);
    saved.config.cancel_timeout_secs = 0;
    write_saved_state(&temp, &saved);
    let controller = TestController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_resume(Vec::new())),
    );
    let tracker = CostTracker::new(Some(10.0), 100);
    let owner = RunOwner::new();
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(Tracer::with_capture()),
            Some(owner.clone()),
        ))
        .await;
    assert_eq!(resumed, vec!["resume-normal".to_string()]);

    let program = parse_program("fn main\n  say \"ok\"\n");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker)
        .with_run_owner(owner.clone());
    executor.run().await.expect("normal run end succeeds");

    assert!(!owner.is_stopped());
    assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 0);
    assert_eq!(
        manager.status("resume-normal"),
        Some(SessionStatus::Running)
    );
}

// Guards: #753 — opening and resuming the default sessions shares the given
// run owner, so ending the run after the budget is used up cancels the resumed
// session once.
#[cfg(unix)]
#[tokio::test]
async fn resume_default_sessions_shares_the_run_owner_with_the_run() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TempRepo::new();
    let root = repo.path.clone();
    let script = root.join("fake-agent.sh");
    fs::write(&script, CANCEL_COUNTING_AGENT).expect("write scripted adapter");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("make scripted adapter executable");
    let adapter_dir = root.join("adapters").join("fake");
    fs::create_dir_all(&adapter_dir).expect("create adapter directory");
    fs::write(
        adapter_dir.join("ADAPTER.toml"),
        format!(
            r#"[adapter]
name = "fake"
command = "{}"
args = []
prompt_delivery = "stdin"
output_format = "text"

[adapter.resume]
args = []
"#,
            script.display()
        ),
    )
    .expect("write adapter config");

    let sessions_dir = default_session_dir(&root);
    fs::create_dir_all(&sessions_dir).expect("create sessions directory");
    let mut saved = saved_state("resume-owner", "fake", SessionStatus::Running, 0.0);
    saved.external_session_id = Some("external-owner".to_string());
    saved.config.cancel_timeout_secs = 1;
    fs::write(
        sessions_dir.join("resume-owner.json"),
        serde_json::to_string_pretty(&saved).expect("serialize saved state"),
    )
    .expect("seed session state");

    let tracker = CostTracker::new(Some(1.0), 100);
    let tracer = Tracer::with_capture();
    let owner = RunOwner::new();
    let manager = forge::runtime::executor::open_default_sessions_if_present(Some(tracer.clone()))
        .expect("stored sessions directory exists");
    forge::runtime::executor::resume_default_sessions(
        &manager,
        SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(tracer.clone()),
            Some(owner.clone()),
        ),
    )
    .await;

    let ready = root.join(".forge-data").join("script-ready");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "scripted adapter did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let program = parse_program(
        r#"fn main
  result = session "next" agent "missing" prompt "p"
  say result
"#,
    );
    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer))
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker.clone())
        .with_run_owner(owner);
    tracker.record_usage(0, 0, 1.0).unwrap_err();

    let err = executor
        .run()
        .await
        .expect_err("the run must end with the budget error");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(
        manager.status("resume-owner"),
        Some(SessionStatus::Cancelled),
        "the resumed session must be cancelled by the run's owner"
    );
    let count = fs::read_to_string(root.join(".forge-data").join("cancel-count"))
        .expect("the scripted adapter records its cancellation");
    assert_eq!(
        count.lines().count(),
        1,
        "the session must be cancelled once"
    );
}

// Guards: #753 — `forge run` creates one run owner before resuming stored
// sessions and gives it to the run, so the same budget-stop cancels the resumed
// session exactly once.
#[cfg(unix)]
#[tokio::test]
async fn forge_run_cancels_resumed_session_once_after_budget_used_up() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TempRepo::new();
    let root = repo.path.clone();
    fs::write(
        root.join("forge.config.toml"),
        r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = 0.001
max_total_tokens = 100
alert_at_pct = 10

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0
"#,
    )
    .expect("write config");
    let script = root.join("fake-agent.sh");
    fs::write(&script, CANCEL_COUNTING_AGENT).expect("write scripted adapter");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("make scripted adapter executable");
    let adapter_dir = root.join("adapters").join("fake-agent");
    fs::create_dir_all(&adapter_dir).expect("create adapter directory");
    fs::write(
        adapter_dir.join("ADAPTER.toml"),
        format!(
            r#"[adapter]
name = "fake-agent"
command = "{}"
args = []
prompt_delivery = "stdin"
output_format = "text"

[adapter.resume]
args = []
"#,
            script.display()
        ),
    )
    .expect("write adapter config");
    let sessions_dir = default_session_dir(&root);
    fs::create_dir_all(&sessions_dir).expect("create sessions directory");
    let mut saved = saved_state("resume-cli", "fake-agent", SessionStatus::Running, 0.0);
    saved.external_session_id = Some("external-cli".to_string());
    saved.config.cancel_timeout_secs = 1;
    fs::write(
        sessions_dir.join("resume-cli.json"),
        serde_json::to_string_pretty(&saved).expect("serialize saved state"),
    )
    .expect("seed session state");
    fs::write(
        root.join("main.forge"),
        r#"use
  llm.reason

fn main
  exec "i=0; while [ ! -f .forge-data/script-ready ] && [ $i -lt 500 ]; do i=$((i + 1)); sleep 0.01; done"
  say reason "budget probe"
"#,
    )
    .expect("write program");

    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"))
            .arg("run")
            .arg("main.forge")
            .current_dir(&root)
            .kill_on_drop(true)
            .env_remove("FORGE_CONFIG")
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("FORGE_PROVIDER")
            .env_remove("FORGE_MOCK")
            .env_remove("FORGE_BUDGET")
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_TRACE")
            .output(),
    )
    .await
    .expect("forge run timed out")
    .expect("failed to execute forge binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let count =
        fs::read_to_string(root.join(".forge-data").join("cancel-count")).unwrap_or_else(|e| {
            panic!(
                "the scripted adapter records its cancellation: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert_eq!(
        count.lines().count(),
        1,
        "the session must be cancelled once"
    );
    let state: SessionState = serde_json::from_str(
        &fs::read_to_string(sessions_dir.join("resume-cli.json"))
            .expect("resumed session state must be rewritten"),
    )
    .expect("valid session state");
    assert_eq!(state.status, SessionStatus::Cancelled);
}

// ── Trace and adapter ───────────────────────────────────────────────────────

#[tokio::test]
async fn budget_exceeded_is_traced_once_when_session_hits_limit_first() {
    let tracker = CostTracker::new(Some(0.25), 100);
    let tracer = Tracer::with_capture();
    let (result, _temp, _manager, _hub) = run_scripted(
        SessionConfig::new("limit-first", "fake"),
        vec![SessionDriverEvent::Progress {
            payload: text_value("p"),
            cost_delta_usd: 0.25,
        }],
        Some(tracker.clone()),
        Some(tracer.clone()),
        None,
    )
    .await;
    assert!(matches!(result, Err(SessionRunError::Budget(_))));
    let log = tracer.captured_log();
    let budget_frames: Vec<_> = log
        .iter()
        .filter(|(name, _)| name == "budget_exceeded")
        .collect();
    assert_eq!(budget_frames.len(), 1, "{log:?}");
    assert_eq!(
        budget_frames[0].1["limit"].as_f64().unwrap() as f32,
        0.25_f32
    );
    let session_cost_pos = log
        .iter()
        .position(|(name, _)| name == "session_cost")
        .expect("session_cost trace");
    let budget_pos = log
        .iter()
        .position(|(name, _)| name == "budget_exceeded")
        .expect("budget_exceeded trace");
    assert!(session_cost_pos < budget_pos, "{log:?}");
    assert_eq!(tracker.summary().total_cost_usd, 0.25_f32);
}

#[tokio::test]
async fn failed_resumed_session_charges_only_total_excess() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let saved = saved_state("resume-failed", "fake", SessionStatus::Running, 0.25);
    write_saved_state(&temp, &saved);
    let hub = DriverHub::default_hub();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub.clone()).with_resume(vec![
            SessionDriverEvent::TotalCost { total_usd: 0.5 },
            SessionDriverEvent::Failed {
                error: "failed after total".to_string(),
            },
        ])),
    );
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let resumed = manager
        .resume_all_with_context(SessionRunContext::new(
            None,
            Some(tracker.clone()),
            Some(tracer.clone()),
            None,
        ))
        .await;
    assert_eq!(resumed, vec!["resume-failed".to_string()]);
    let state = manager.wait("resume-failed").await.unwrap();
    assert_eq!(state.status, SessionStatus::Failed);
    assert_close(state.cost_usd, 0.5);
    assert_close(tracker.summary().total_cost_usd, 0.25);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 1);
    assert_close(frames[0]["cost_delta_usd"].as_f64().unwrap() as f32, 0.25);
}

#[tokio::test]
async fn failed_session_total_after_increment_is_charged_once() {
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracer = Tracer::with_capture();
    let (result, temp, _manager, _hub) = run_scripted(
        SessionConfig::new("failed-total", "fake"),
        vec![
            SessionDriverEvent::Progress {
                payload: text_value("p"),
                cost_delta_usd: 0.20,
            },
            SessionDriverEvent::TotalCost { total_usd: 0.20 },
            SessionDriverEvent::Failed {
                error: "adapter failed".to_string(),
            },
        ],
        Some(tracker.clone()),
        Some(tracer.clone()),
        None,
    )
    .await;
    assert!(
        matches!(result, Err(SessionRunError::Other(ref error)) if error == "adapter failed"),
        "{result:?}"
    );
    let states = read_persisted_states(&temp);
    let state = &states[0];
    assert_eq!(state.status, SessionStatus::Failed);
    assert_close(state.cost_usd, 0.20);
    assert_close(tracker.summary().total_cost_usd, 0.20);
    let frames = session_cost_frames(&tracer);
    assert_eq!(frames.len(), 1);
    assert_close(frames[0]["cost_delta_usd"].as_f64().unwrap() as f32, 0.20);
}

#[tokio::test]
async fn failed_session_reported_cost_is_charged() {
    let tracker = CostTracker::new(Some(10.0), 100);
    let (result, temp, _manager, _hub) = run_scripted(
        SessionConfig::new("failed-cost", "fake"),
        vec![
            SessionDriverEvent::Cost { delta_usd: 0.25 },
            SessionDriverEvent::Failed {
                error: "adapter failed".to_string(),
            },
        ],
        Some(tracker.clone()),
        Some(Tracer::with_capture()),
        None,
    )
    .await;
    assert!(
        matches!(result, Err(SessionRunError::Other(ref error)) if error == "adapter failed"),
        "{result:?}"
    );
    let states = read_persisted_states(&temp);
    let state = &states[0];
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.cost_usd, 0.25_f32);
    assert_eq!(tracker.summary().total_cost_usd, 0.25_f32);
}

#[cfg(unix)] // starts /bin/sh
#[tokio::test]
async fn adapter_failure_sends_reported_cost_before_failed() {
    let adapter = AdapterConfig {
        name: "scripted".to_string(),
        description: String::new(),
        command: "/bin/sh".to_string(),
        args: vec![
            "-c".to_string(),
            r#"printf '%s\n' '{"type":"result","subtype":"error","error":"boom","total_cost_usd":0.25}'; exit 1"#
                .to_string(),
        ],
        prompt_delivery: PromptDelivery::Stdin,
        output_format: OutputFormat::StreamJson,
        flags: HashMap::new(),
        resume: None,
        permissions: None,
        result_mapping: ResultMappingConfig {
            plan: Some("result".to_string()),
            patch_summary: None,
            files_changed: None,
            cost_usd: Some("total_cost_usd".to_string()),
            session_id: Some("session_id".to_string()),
            confidence_default: 0.8,
            metadata: HashMap::new(),
        },
        progress: Some(ProgressConfig {
            event_field: "type".to_string(),
            progress_types: vec!["assistant".to_string()],
            result_type: Some("result".to_string()),
            success_field: Some("subtype".to_string()),
            success_value: Some("success".to_string()),
        }),
        path: PathBuf::from("scripted/ADAPTER.toml"),
    };
    let driver = ConfigDrivenDriver::new(adapter);
    let mut handle = driver
        .start("sid", &SessionConfig::new("adapter", "scripted"))
        .await
        .expect("script starts");
    let first = handle.events.recv().await.expect("cost event");
    match first {
        SessionDriverEvent::TotalCost { total_usd } => {
            assert!((total_usd - 0.25).abs() < 1e-9, "{total_usd}");
        }
        _ => panic!("expected TotalCost before Failed"),
    }
    let second = handle.events.recv().await.expect("failed event");
    match second {
        SessionDriverEvent::Failed { error } => assert!(error.contains("boom"), "{error}"),
        _ => panic!("expected Failed after TotalCost"),
    }
}
