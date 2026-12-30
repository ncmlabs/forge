// Session stop ordering and terminal-state rules (#763).
// Scripted drivers and controllers only: channels for ordering, paused time
// for deadlines, no network and no sleeps.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionController, SessionDriver, SessionDriverEvent,
    SessionEvent, SessionListener, SessionManager, SessionRunContext, SessionRunError,
    SessionRuntimeHandle, SessionState, SessionStatus,
};
use forge::runtime::verification::{
    Claim, ClaimKind, Contradiction, ContradictionSeverity, Evidence, EvidenceKind,
    EvidencePolarity,
};
use forge::runtime::verification_engine::{
    StageResult, Validator, VerificationContext, VerificationEngine,
};
use forge::tracer::Tracer;
use forge::types::ConfidenceSource;
use tokio::sync::{mpsc, Notify};

fn new_manager(temp: &tempfile::TempDir) -> Arc<SessionManager> {
    Arc::new(SessionManager::new(default_session_dir(temp.path())))
}

fn new_manager_with_tracer(temp: &tempfile::TempDir, tracer: Tracer) -> Arc<SessionManager> {
    Arc::new(SessionManager::new(default_session_dir(temp.path())).with_tracer(Some(tracer)))
}

fn capture_events(manager: &Arc<SessionManager>) -> mpsc::UnboundedReceiver<SessionEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let listener: SessionListener = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    manager.add_listener(listener);
    rx
}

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

async fn wait_terminal(manager: &Arc<SessionManager>, id: &str) -> SessionState {
    tokio::time::timeout(Duration::from_secs(3), manager.wait(id))
        .await
        .expect("timed out waiting for terminal state")
        .expect("session wait failed")
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if cond() {
            return;
        }
        if std::time::Instant::now() >= deadline {
            panic!("condition not reached");
        }
        tokio::task::yield_now().await;
    }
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

fn drain_events(rx: &mut mpsc::UnboundedReceiver<SessionEvent>) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

fn terminal_counts(events: &[SessionEvent]) -> (usize, usize, usize) {
    let completed = events
        .iter()
        .filter(|event| matches!(event, SessionEvent::Completed { .. }))
        .count();
    let cancelled = events
        .iter()
        .filter(|event| matches!(event, SessionEvent::Cancelled { .. }))
        .count();
    let failed = events
        .iter()
        .filter(|event| matches!(event, SessionEvent::Failed { .. }))
        .count();
    (completed, cancelled, failed)
}

struct Gate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        })
    }

    async fn enter(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn entered(&self) {
        self.entered.notified().await;
    }

    fn release(&self) {
        self.release.notify_one();
    }
}

struct FakeController {
    cancel_requests: AtomicUsize,
    kill_requests: AtomicUsize,
    cancel_fail: AtomicBool,
    kill_failures: AtomicUsize,
    cancel_gate: Mutex<Option<Arc<Gate>>>,
    kill_gate: Mutex<Option<Arc<Gate>>>,
    on_cancel: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    on_kill: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl FakeController {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancel_requests: AtomicUsize::new(0),
            kill_requests: AtomicUsize::new(0),
            cancel_fail: AtomicBool::new(false),
            kill_failures: AtomicUsize::new(0),
            cancel_gate: Mutex::new(None),
            kill_gate: Mutex::new(None),
            on_cancel: Mutex::new(None),
            on_kill: Mutex::new(None),
        })
    }

    fn cancel_count(&self) -> usize {
        self.cancel_requests.load(Ordering::SeqCst)
    }

    fn kill_count(&self) -> usize {
        self.kill_requests.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SessionController for FakeController {
    async fn request_cancel(&self) -> Result<(), String> {
        self.cancel_requests.fetch_add(1, Ordering::SeqCst);
        let gate = self.cancel_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.enter().await;
        }
        if let Some(ref f) = *self.on_cancel.lock().unwrap() {
            f();
        }
        if self.cancel_fail.load(Ordering::SeqCst) {
            Err("request_cancel failed".to_string())
        } else {
            Ok(())
        }
    }

    async fn force_kill(&self) -> Result<(), String> {
        self.kill_requests.fetch_add(1, Ordering::SeqCst);
        let gate = self.kill_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.enter().await;
        }
        if let Some(ref f) = *self.on_kill.lock().unwrap() {
            f();
        }
        if self.kill_failures.load(Ordering::SeqCst) > 0 {
            self.kill_failures.fetch_sub(1, Ordering::SeqCst);
            Err("force_kill failed".to_string())
        } else {
            Ok(())
        }
    }
}

struct DriverHub {
    controller: Arc<FakeController>,
    start_txs: Mutex<Vec<mpsc::UnboundedSender<SessionDriverEvent>>>,
    resume_txs: Mutex<Vec<mpsc::UnboundedSender<SessionDriverEvent>>>,
}

impl DriverHub {
    fn new(controller: Arc<FakeController>) -> Arc<Self> {
        Arc::new(Self {
            controller,
            start_txs: Mutex::new(Vec::new()),
            resume_txs: Mutex::new(Vec::new()),
        })
    }

    fn send(&self, event: SessionDriverEvent) {
        let tx = self.start_txs.lock().unwrap().last().cloned();
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }

    fn close_events(&self) {
        self.start_txs.lock().unwrap().clear();
    }

    fn send_resume(&self, event: SessionDriverEvent) {
        let tx = self.resume_txs.lock().unwrap().last().cloned();
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }
}

enum ResumeOutcome {
    Handle,
    Missing,
    Error(String),
}

struct ScriptedDriver {
    hub: Arc<DriverHub>,
    start_events: Vec<SessionDriverEvent>,
    start_gate: Option<Arc<Gate>>,
    start_error: Option<String>,
    resume_outcome: ResumeOutcome,
    resume_gate: Option<Arc<Gate>>,
    resume_events: Vec<SessionDriverEvent>,
    on_start: Option<Arc<dyn Fn() + Send + Sync>>,
    on_resume: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ScriptedDriver {
    fn new(hub: Arc<DriverHub>) -> Self {
        Self {
            hub,
            start_events: Vec::new(),
            start_gate: None,
            start_error: None,
            resume_outcome: ResumeOutcome::Missing,
            resume_gate: None,
            resume_events: Vec::new(),
            on_start: None,
            on_resume: None,
        }
    }

    fn with_start_events(mut self, events: Vec<SessionDriverEvent>) -> Self {
        self.start_events = events;
        self
    }

    fn with_start_gate(mut self, gate: Arc<Gate>) -> Self {
        self.start_gate = Some(gate);
        self
    }

    fn with_start_error(mut self, error: &str) -> Self {
        self.start_error = Some(error.to_string());
        self
    }

    fn with_resume_handle(mut self) -> Self {
        self.resume_outcome = ResumeOutcome::Handle;
        self
    }

    fn with_resume_gate(mut self, gate: Arc<Gate>) -> Self {
        self.resume_gate = Some(gate);
        self
    }

    fn with_resume_error(mut self, error: &str) -> Self {
        self.resume_outcome = ResumeOutcome::Error(error.to_string());
        self
    }

    fn with_resume_events(mut self, events: Vec<SessionDriverEvent>) -> Self {
        self.resume_events = events;
        self
    }

    fn with_on_start(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_start = Some(Arc::new(hook));
        self
    }

    fn with_on_resume(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_resume = Some(Arc::new(hook));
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
        if let Some(gate) = self.start_gate.clone() {
            gate.enter().await;
        }
        if let Some(ref hook) = self.on_start {
            hook();
        }
        if let Some(ref error) = self.start_error {
            return Err(error.clone());
        }
        let (tx, rx) = mpsc::unbounded_channel();
        for event in &self.start_events {
            let _ = tx.send(event.clone());
        }
        self.hub.start_txs.lock().unwrap().push(tx);
        Ok(SessionRuntimeHandle {
            external_session_id: Some("external-1".to_string()),
            process_id: Some(42),
            events: rx,
            controller: self.hub.controller.clone(),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        if let Some(gate) = self.resume_gate.clone() {
            gate.enter().await;
        }
        if let Some(ref hook) = self.on_resume {
            hook();
        }
        match &self.resume_outcome {
            ResumeOutcome::Missing => Ok(None),
            ResumeOutcome::Error(error) => Err(error.clone()),
            ResumeOutcome::Handle => {
                let (tx, rx) = mpsc::unbounded_channel();
                for event in &self.resume_events {
                    let _ = tx.send(event.clone());
                }
                self.hub.resume_txs.lock().unwrap().push(tx);
                Ok(Some(SessionRuntimeHandle {
                    external_session_id: Some("external-resume".to_string()),
                    process_id: Some(43),
                    events: rx,
                    controller: self.hub.controller.clone(),
                }))
            }
        }
    }
}

fn saved_state(id: &str, agent: &str) -> SessionState {
    let now = chrono::Utc::now();
    SessionState {
        id: id.to_string(),
        config: SessionConfig::new(id, agent),
        status: SessionStatus::Running,
        external_session_id: Some("external-old".to_string()),
        process_id: Some(7),
        started_at: now,
        updated_at: now,
        cost_usd: 0.0,
        budget_exceeded: false,
        latest_progress: None,
        progress_events: Vec::new(),
        output: None,
        error: None,
        contradiction_summary: None,
    }
}

fn write_saved_state(temp: &tempfile::TempDir, state: &SessionState) {
    let dir = default_session_dir(temp.path());
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.json", state.id));
    fs::write(path, serde_json::to_string_pretty(state).unwrap()).unwrap();
}

fn break_sessions_dir(sessions_dir: &std::path::Path, backup: &std::path::Path) {
    if sessions_dir.is_dir() {
        let _ = fs::remove_dir_all(backup);
        fs::rename(sessions_dir, backup).unwrap();
    }
    fs::write(sessions_dir, b"not a directory").unwrap();
}

fn restore_sessions_dir(sessions_dir: &std::path::Path, backup: &std::path::Path) {
    if sessions_dir.is_file() {
        fs::remove_file(sessions_dir).unwrap();
    }
    if backup.is_dir() {
        fs::rename(backup, sessions_dir).unwrap();
    }
}

#[tokio::test]
async fn two_cancel_calls_at_once_run_one_kill() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let cancel_gate = Gate::new();
    *controller.cancel_gate.lock().unwrap() = Some(cancel_gate.clone());
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    manager.cancel(&id).unwrap();
    cancel_gate.entered().await;
    assert_eq!(controller.cancel_count(), 1);
    cancel_gate.release();
    let state = manager.wait(&id).await.unwrap();
    assert_eq!(
        state.status,
        forge::runtime::session_manager::SessionStatus::Cancelled
    );
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
}

// ── R2: outcome table ───────────────────────────────────────────────────────

#[tokio::test]
async fn cancel_then_success_within_grace_ends_done() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let cancel_gate = Gate::new();
    *controller.cancel_gate.lock().unwrap() = Some(cancel_gate.clone());
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    cancel_gate.entered().await;
    hub.send(SessionDriverEvent::Completed {
        result: text_value("ok"),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Done);
    assert_eq!(state.output.unwrap().value.to_string(), "ok");
    assert_eq!(state.error, None);
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 0);
    cancel_gate.release();
    tokio::task::yield_now().await;

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (1, 0, 0), "{events:?}");
}

// ── Correction 1: failed attach stays failed ────────────────────────────────

#[tokio::test]
async fn attach_save_failure_kill_failure_then_reported_success_stays_failed() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    controller.kill_failures.store(1, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    let sessions_dir_hook = sessions_dir.clone();
    let backup_hook = backup.clone();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub.clone())
                .with_on_start(move || break_sessions_dir(&sessions_dir_hook, &backup_hook)),
        ),
    );
    let mut events = capture_events(&manager);
    let manager_spawn = manager.clone();
    let spawn_task =
        tokio::spawn(async move { manager_spawn.spawn(SessionConfig::new("s", "fake")).await });
    let SessionEvent::Spawned { session_id: id } = wait_event(&mut events, |event| {
        matches!(event, SessionEvent::Spawned { .. })
    })
    .await
    else {
        unreachable!()
    };
    let storage_error = tokio::time::timeout(Duration::from_secs(3), spawn_task)
        .await
        .expect("spawn timed out")
        .unwrap()
        .expect_err("attach save failure must fail spawn");
    assert!(!storage_error.is_empty());
    assert_eq!(controller.kill_count(), 1);
    assert_eq!(controller.cancel_count(), 0);
    let state = manager.session_state(&id).unwrap();
    assert!(
        !state.status.is_terminal(),
        "failed kill must keep the session live: {state:?}"
    );
    assert!(state.output.is_none());

    hub.send(SessionDriverEvent::Completed {
        result: agent_result_with_cost(0.5),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some(storage_error.as_str()));
    assert!(state.output.is_none());
    assert!((state.cost_usd - 0.5).abs() < 1e-6, "{}", state.cost_usd);
    assert_eq!(controller.kill_count(), 1);
    assert_eq!(controller.cancel_count(), 0);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

// ── Correction 2: first save failure ────────────────────────────────────────

#[tokio::test]
async fn spawn_first_save_failure_marks_session_failed() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut events = capture_events(&manager);
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    break_sessions_dir(&sessions_dir, &backup);
    let storage_error = manager
        .spawn(SessionConfig::new("s", "fake"))
        .await
        .expect_err("first save failure must fail spawn");
    assert!(!storage_error.is_empty());
    let SessionEvent::Failed {
        session_id: id,
        error,
    } = wait_event(&mut events, |event| {
        matches!(event, SessionEvent::Failed { .. })
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(error, storage_error);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some(storage_error.as_str()));
    assert!(state.output.is_none());
    assert_eq!(manager.status(&id), Some(SessionStatus::Failed));
}

#[tokio::test]
async fn cancel_then_driver_failure_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    hub.send(SessionDriverEvent::Failed {
        error: "driver died".to_string(),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("driver died"));
    assert!(state.output.is_none());

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn driver_failure_then_cancel_stays_failed() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    hub.send(SessionDriverEvent::Failed {
        error: "driver died".to_string(),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some("driver died"));
    assert!(state.output.is_none());

    manager.cancel(&id).unwrap();
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some("driver died"));
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

#[tokio::test]
async fn cancel_then_stream_close_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    hub.close_events();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(
        state.error.as_deref(),
        Some("session driver event stream closed")
    );

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

async fn wait_timeout_accepted(manager: &Arc<SessionManager>, id: &str) {
    wait_until(|| {
        manager
            .session_state(id)
            .and_then(|state| state.error)
            .as_deref()
            == Some("session timed out after 1s")
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn timeout_stop_ignores_reported_success() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.timeout_secs = Some(1);
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_timeout_accepted(&manager, &id).await;
    hub.send(SessionDriverEvent::Completed {
        result: text_value("late success"),
    });

    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));
    assert!(state.output.is_none());
    assert!(!state.budget_exceeded);

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

struct GatedValidator(Arc<Gate>);

#[async_trait]
impl Validator for GatedValidator {
    fn name(&self) -> &str {
        "gated"
    }

    async fn validate(&self, _ctx: &VerificationContext) -> StageResult {
        self.0.enter().await;
        StageResult::empty()
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_accepted_during_verification_still_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let verification_gate = Gate::new();
    let mut engine = VerificationEngine::new();
    engine.add(Box::new(GatedValidator(verification_gate.clone())));
    let manager = Arc::new(
        SessionManager::new(default_session_dir(temp.path())).with_verification_engine(engine),
    );
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.timeout_secs = Some(1);
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    tokio::task::yield_now().await;
    hub.send(SessionDriverEvent::Completed {
        result: text_value("verified too late"),
    });
    verification_gate.entered().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_timeout_accepted(&manager, &id).await;
    verification_gate.release();

    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));
    assert!(state.output.is_none());

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn own_budget_stop_ignores_reported_success_and_returns_error() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.budget_usd = Some(1.0);
    config.cancel_timeout_secs = 30;
    let manager_run = manager.clone();
    let task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, None, None, None),
            )
            .await
    });
    let SessionEvent::Spawned { session_id: id } = wait_event(&mut events, |event| {
        matches!(event, SessionEvent::Spawned { .. })
    })
    .await
    else {
        unreachable!()
    };

    hub.send(SessionDriverEvent::Cost { delta_usd: 2.0 });
    hub.send(SessionDriverEvent::Completed {
        result: text_value("late success"),
    });
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run timed out")
        .unwrap();
    match result {
        Err(SessionRunError::Other(message)) => {
            assert!(message.contains("session budget exceeded"), "{message}");
        }
        other => panic!("expected Other budget error, got {other:?}"),
    }
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.budget_exceeded);
    assert!(state
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("session budget exceeded"));
    assert!(state.output.is_none());

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn run_budget_stop_ignores_reported_success_and_returns_budget_error() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(1.0), 100);
    let config = {
        let mut config = SessionConfig::new("s", "fake");
        config.cancel_timeout_secs = 30;
        config
    };
    let manager_run = manager.clone();
    let tracker_run = tracker.clone();
    let task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_run), None, None),
            )
            .await
    });
    let SessionEvent::Spawned { session_id: id } = wait_event(&mut events, |event| {
        matches!(event, SessionEvent::Spawned { .. })
    })
    .await
    else {
        unreachable!()
    };

    hub.send(SessionDriverEvent::Cost { delta_usd: 2.0 });
    hub.send(SessionDriverEvent::Completed {
        result: text_value("late success"),
    });
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run timed out")
        .unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.budget_exceeded);
    assert!(state
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("budget exceeded"));
    assert!(state.output.is_none());

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test(start_paused = true)]
async fn late_completion_after_forced_stop_charges_once_and_stays_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.timeout_secs = Some(1);
    config.cancel_timeout_secs = 0;
    let id = manager.spawn(config).await.unwrap();

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));

    hub.send(SessionDriverEvent::Completed {
        result: agent_result_with_cost(0.25),
    });
    wait_until(|| {
        manager
            .session_state(&id)
            .is_some_and(|state| (state.cost_usd - 0.25).abs() < 1e-6)
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.output.is_none());
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn own_budget_stop_skips_completion_hook() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" budget 1 gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result
"#;
    let program = forge::parser::parse(src).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::new(FakeController::new());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_events(vec![
            SessionDriverEvent::Cost { delta_usd: 2.0 },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.0),
            },
        ])),
    );
    let bus = EventBus::new_shared(None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_event_bus(bus)
        .with_session_manager(manager)
        .with_cost_tracker(CostTracker::new(Some(10.0), 100));
    let err = executor
        .run()
        .await
        .expect_err("own budget stop must fail the expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message.contains("session budget exceeded")),
        "{err:?}"
    );
    assert!(executor.outputs().is_empty());
    assert!(hook_rx.try_recv().is_err(), "completion hook must not run");
}

// ── R3: terminal only after the process ended ───────────────────────────────

#[tokio::test]
async fn request_cancel_failure_escalates_to_force_kill() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    controller.cancel_fail.store(true, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("cancel request failed"));
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

fn assert_kill_failure_traced(tracer: &Tracer) {
    let log = tracer.captured_log();
    assert!(
        log.iter().any(|(name, frame)| {
            name == "session_failed"
                && frame["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("force kill failed"))
        }),
        "{log:?}"
    );
}

#[tokio::test]
async fn kill_failure_keeps_session_live_and_later_cancel_retries() {
    let temp = tempfile::tempdir().unwrap();
    let tracer = Tracer::with_capture();
    let manager = new_manager_with_tracer(&temp, tracer.clone());
    let controller = FakeController::new();
    controller.kill_failures.store(1, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    wait_until(|| {
        controller.kill_count() == 1
            && manager.session_state(&id).is_some_and(|state| {
                state
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("force kill failed"))
            })
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert!(!state.status.is_terminal(), "{state:?}");
    assert_kill_failure_traced(&tracer);
    let events_before = drain_events(&mut events);
    assert_eq!(
        terminal_counts(&events_before),
        (0, 0, 0),
        "{events_before:?}"
    );

    manager.cancel(&id).unwrap();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error, None);
    assert_eq!(controller.cancel_count(), 2);
    assert_eq!(controller.kill_count(), 2);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn kill_failure_then_reported_success_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    controller.kill_failures.store(1, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    wait_until(|| {
        controller.kill_count() == 1
            && manager
                .session_state(&id)
                .is_some_and(|state| state.error.is_some())
    })
    .await;
    hub.send(SessionDriverEvent::Completed {
        result: text_value("too late"),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.output.is_none());
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn stream_close_force_kills_then_fails_without_stop() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let kill_gate = Gate::new();
    *controller.kill_gate.lock().unwrap() = Some(kill_gate.clone());
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    hub.close_events();
    kill_gate.entered().await;
    assert_eq!(controller.kill_count(), 1);
    let state = manager.session_state(&id).unwrap();
    assert!(
        !state.status.is_terminal(),
        "terminal state published before process ended: {state:?}"
    );
    kill_gate.release();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(
        state.error.as_deref(),
        Some("session driver event stream closed")
    );
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

#[tokio::test]
async fn stream_close_after_cancel_force_kills_then_cancels() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let kill_gate = Gate::new();
    *controller.kill_gate.lock().unwrap() = Some(kill_gate.clone());
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    manager.cancel(&id).unwrap();
    hub.close_events();
    kill_gate.entered().await;
    let state = manager.session_state(&id).unwrap();
    assert!(
        !state.status.is_terminal(),
        "terminal state published before process ended: {state:?}"
    );
    kill_gate.release();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(
        state.error.as_deref(),
        Some("session driver event stream closed")
    );
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn stream_close_kill_failure_keeps_session_live_until_cancel_retries() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    controller.kill_failures.store(1, Ordering::SeqCst);
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let id = manager.spawn(config).await.unwrap();

    hub.close_events();
    wait_until(|| {
        controller.kill_count() == 1
            && manager.session_state(&id).is_some_and(|state| {
                state
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("force kill failed"))
            })
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert!(!state.status.is_terminal(), "{state:?}");
    let events_before = drain_events(&mut events);
    assert_eq!(
        terminal_counts(&events_before),
        (0, 0, 0),
        "{events_before:?}"
    );

    manager.cancel(&id).unwrap();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(controller.kill_count(), 2);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn stream_close_kill_failure_during_stop_keeps_one_request_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let cancel_gate = Gate::new();
    *controller.cancel_gate.lock().unwrap() = Some(cancel_gate.clone());
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let id = manager.spawn(config).await.unwrap();

    controller.kill_failures.store(1, Ordering::SeqCst);
    manager.cancel(&id).unwrap();
    cancel_gate.entered().await;
    assert_eq!(controller.cancel_count(), 1);
    hub.close_events();
    wait_until(|| {
        controller.kill_count() == 1
            && manager.session_state(&id).is_some_and(|state| {
                state
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("force kill failed"))
            })
    })
    .await;
    assert!(!manager.session_state(&id).unwrap().status.is_terminal());

    manager.cancel(&id).unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(controller.cancel_count(), 1);

    controller.cancel_fail.store(true, Ordering::SeqCst);
    cancel_gate.release();
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 2);
}

// ── R4: stop during start or resume ─────────────────────────────────────────

async fn wait_spawned(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> String {
    match wait_event(events, |event| {
        matches!(event, SessionEvent::Spawned { .. })
    })
    .await
    {
        SessionEvent::Spawned { session_id } => session_id,
        _ => unreachable!(),
    }
}

async fn wait_resume_attempted(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> String {
    match wait_event(events, |event| {
        matches!(event, SessionEvent::ResumeAttempted { .. })
    })
    .await
    {
        SessionEvent::ResumeAttempted { session_id } => session_id,
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn cancel_during_start_waits_for_handle_and_then_cancels() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let start_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_gate(start_gate.clone())),
    );
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let manager_spawn = manager.clone();
    let spawn_task = tokio::spawn(async move { manager_spawn.spawn(config).await });
    let id = wait_spawned(&mut events).await;
    start_gate.entered().await;

    manager.cancel(&id).unwrap();
    tokio::task::yield_now().await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Starting);
    assert!(!state.status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    let manager_wait = manager.clone();
    let id_wait = id.clone();
    let waiter = tokio::spawn(async move { manager_wait.wait(&id_wait).await });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished(), "wait must keep waiting during start");
    let events_before = drain_events(&mut events);
    assert_eq!(
        terminal_counts(&events_before),
        (0, 0, 0),
        "{events_before:?}"
    );

    start_gate.release();
    let spawned = tokio::time::timeout(Duration::from_secs(3), spawn_task)
        .await
        .expect("spawn timed out")
        .unwrap()
        .expect("spawn succeeds");
    assert_eq!(spawned, id);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let waited = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .expect("wait timed out")
        .unwrap()
        .unwrap();
    assert_eq!(waited.status, SessionStatus::Cancelled);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test(start_paused = true)]
async fn timeout_during_start_cancels_once_handle_arrives() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let start_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_gate(start_gate.clone())),
    );
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.timeout_secs = Some(1);
    config.cancel_timeout_secs = 0;
    let manager_spawn = manager.clone();
    let spawn_task = tokio::spawn(async move { manager_spawn.spawn(config).await });
    let id = wait_spawned(&mut events).await;
    start_gate.entered().await;
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_until(|| {
        manager
            .session_state(&id)
            .and_then(|state| state.error)
            .as_deref()
            == Some("session timed out after 1s")
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Starting);
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    start_gate.release();
    let spawned = tokio::time::timeout(Duration::from_secs(3), spawn_task)
        .await
        .expect("spawn timed out")
        .unwrap()
        .expect("spawn succeeds");
    assert_eq!(spawned, id);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn run_budget_exhausted_during_start_stops_after_handle_arrives() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let start_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_gate(start_gate.clone())),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(1.0), 100);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 0;
    let manager_run = manager.clone();
    let tracker_run = tracker.clone();
    let run_task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_run), None, None),
            )
            .await
    });
    let id = wait_spawned(&mut events).await;
    start_gate.entered().await;

    tracker.record_usage(0, 0, 1.0).unwrap_err();
    wait_until(|| {
        manager.session_state(&id).is_some_and(|state| {
            state.budget_exceeded
                && state
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("budget exceeded"))
        })
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Starting);
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    start_gate.release();
    let result = tokio::time::timeout(Duration::from_secs(3), run_task)
        .await
        .expect("run timed out")
        .unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.budget_exceeded);
    assert!(state.output.is_none());
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn start_failure_with_accepted_stop_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let start_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_start_gate(start_gate.clone())
                .with_start_error("start broke"),
        ),
    );
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let manager_spawn = manager.clone();
    let spawn_task = tokio::spawn(async move { manager_spawn.spawn(config).await });
    let id = wait_spawned(&mut events).await;
    start_gate.entered().await;

    manager.cancel(&id).unwrap();
    tokio::task::yield_now().await;
    assert!(!manager.session_state(&id).unwrap().status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    start_gate.release();
    let result = tokio::time::timeout(Duration::from_secs(3), spawn_task)
        .await
        .expect("spawn timed out")
        .unwrap();
    match result {
        Err(error) => assert!(error.contains("start broke"), "{error}"),
        other => panic!("expected start error, got {other:?}"),
    }
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("start broke"));
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn start_failure_without_stop_still_fails() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let hub = DriverHub::new(FakeController::new());
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_error("start broke")),
    );
    let mut events = capture_events(&manager);
    let result = manager.spawn(SessionConfig::new("s", "fake")).await;
    match result {
        Err(error) => assert!(error.contains("start broke"), "{error}"),
        other => panic!("expected start error, got {other:?}"),
    }
    let id = wait_spawned(&mut events).await;
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some("start broke"));
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

#[tokio::test]
async fn start_failure_after_budget_exhaustion_cancels_with_budget_error() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let start_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_start_gate(start_gate.clone())
                .with_start_error("start broke"),
        ),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(1.0), 100);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let manager_run = manager.clone();
    let tracker_run = tracker.clone();
    let run_task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_run), None, None),
            )
            .await
    });
    let id = wait_spawned(&mut events).await;
    start_gate.entered().await;

    tracker.record_usage(0, 0, 1.0).unwrap_err();
    wait_until(|| {
        manager
            .session_state(&id)
            .is_some_and(|state| state.budget_exceeded)
    })
    .await;
    start_gate.release();
    let result = tokio::time::timeout(Duration::from_secs(3), run_task)
        .await
        .expect("run timed out")
        .unwrap();
    assert!(
        matches!(result, Err(SessionRunError::Budget(_))),
        "{result:?}"
    );
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.budget_exceeded);
    assert!(state
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("budget exceeded"));
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn cancel_during_resume_waits_for_handle_and_then_cancels() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-me", "fake");
    saved.config.cancel_timeout_secs = 0;
    write_saved_state(&temp, &saved);
    let controller = FakeController::new();
    let resume_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_resume_handle()
                .with_resume_gate(resume_gate.clone()),
        ),
    );
    let mut events = capture_events(&manager);
    let manager_resume = manager.clone();
    let resume_task = tokio::spawn(async move { manager_resume.resume_all().await });
    let id = wait_resume_attempted(&mut events).await;
    assert_eq!(id, "resume-me");
    resume_gate.entered().await;

    manager.cancel(&id).unwrap();
    tokio::task::yield_now().await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Running);
    assert!(!state.status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    resume_gate.release();
    let resumed = tokio::time::timeout(Duration::from_secs(3), resume_task)
        .await
        .expect("resume timed out")
        .unwrap();
    assert_eq!(resumed, vec![id.clone()]);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn resume_failure_with_accepted_stop_ends_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let saved = saved_state("resume-me", "fake");
    write_saved_state(&temp, &saved);
    let controller = FakeController::new();
    let resume_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_resume_gate(resume_gate.clone())
                .with_resume_error("resume broke"),
        ),
    );
    let mut events = capture_events(&manager);
    let manager_resume = manager.clone();
    let resume_task = tokio::spawn(async move { manager_resume.resume_all().await });
    let id = wait_resume_attempted(&mut events).await;
    resume_gate.entered().await;

    manager.cancel(&id).unwrap();
    tokio::task::yield_now().await;
    assert!(!manager.session_state(&id).unwrap().status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    resume_gate.release();
    let resumed = tokio::time::timeout(Duration::from_secs(3), resume_task)
        .await
        .expect("resume timed out")
        .unwrap();
    assert!(resumed.is_empty());
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("resume broke"));
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test(start_paused = true)]
async fn timeout_during_resume_cancels_once_handle_arrives() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-me", "fake");
    saved.config.timeout_secs = Some(1);
    saved.config.cancel_timeout_secs = 0;
    write_saved_state(&temp, &saved);
    let controller = FakeController::new();
    let resume_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_resume_handle()
                .with_resume_gate(resume_gate.clone()),
        ),
    );
    let mut events = capture_events(&manager);
    let manager_resume = manager.clone();
    let resume_task = tokio::spawn(async move { manager_resume.resume_all().await });
    let id = wait_resume_attempted(&mut events).await;
    resume_gate.entered().await;
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_until(|| {
        manager
            .session_state(&id)
            .and_then(|state| state.error)
            .as_deref()
            == Some("session timed out after 1s")
    })
    .await;
    assert!(!manager.session_state(&id).unwrap().status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    resume_gate.release();
    let resumed = tokio::time::timeout(Duration::from_secs(3), resume_task)
        .await
        .expect("resume timed out")
        .unwrap();
    assert_eq!(resumed, vec![id.clone()]);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

#[tokio::test]
async fn run_budget_exhausted_during_resume_stops_after_handle_arrives() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-me", "fake");
    saved.config.cancel_timeout_secs = 0;
    write_saved_state(&temp, &saved);
    let controller = FakeController::new();
    let resume_gate = Gate::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_resume_handle()
                .with_resume_gate(resume_gate.clone()),
        ),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(1.0), 100);
    let manager_resume = manager.clone();
    let tracker_resume = tracker.clone();
    let resume_task = tokio::spawn(async move {
        manager_resume
            .resume_all_with_context(SessionRunContext::new(
                None,
                Some(tracker_resume),
                None,
                None,
            ))
            .await
    });
    let id = wait_resume_attempted(&mut events).await;
    resume_gate.entered().await;

    tracker.record_usage(0, 0, 1.0).unwrap_err();
    wait_until(|| {
        manager
            .session_state(&id)
            .is_some_and(|state| state.budget_exceeded)
    })
    .await;
    assert!(!manager.session_state(&id).unwrap().status.is_terminal());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    resume_gate.release();
    let resumed = tokio::time::timeout(Duration::from_secs(3), resume_task)
        .await
        .expect("resume timed out")
        .unwrap();
    assert_eq!(resumed, vec![id.clone()]);
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Cancelled);
    assert!(state.budget_exceeded);
    assert_eq!(controller.cancel_count(), 1);
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
}

// ── R5: attach persist failure ──────────────────────────────────────────────

#[tokio::test]
async fn start_attach_save_failure_kills_fails_with_storage_error_and_charges_costs() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    let sessions_dir_hook = sessions_dir.clone();
    let backup_hook = backup.clone();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub.clone())
                .with_on_start(move || break_sessions_dir(&sessions_dir_hook, &backup_hook))
                .with_start_events(vec![
                    SessionDriverEvent::Progress {
                        payload: text_value("working"),
                        cost_delta_usd: 0.25,
                    },
                    SessionDriverEvent::Completed {
                        result: agent_result_with_cost(0.5),
                    },
                ]),
        ),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(10.0), 100);
    let mut config = SessionConfig::new("s", "fake");
    config.cancel_timeout_secs = 30;
    let manager_run = manager.clone();
    let tracker_run = tracker.clone();
    let run_task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_run), None, None),
            )
            .await
    });
    let SessionEvent::Spawned { session_id: id } = wait_event(&mut events, |event| {
        matches!(event, SessionEvent::Spawned { .. })
    })
    .await
    else {
        unreachable!()
    };
    let result = tokio::time::timeout(Duration::from_secs(3), run_task)
        .await
        .expect("run timed out")
        .unwrap();
    let storage_error = match result {
        Err(SessionRunError::Other(error)) => error,
        other => panic!("expected storage error, got {other:?}"),
    };
    assert!(!storage_error.is_empty());
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some(storage_error.as_str()));
    assert!(state.output.is_none());
    assert!((state.cost_usd - 0.5).abs() < 1e-6, "{}", state.cost_usd);
    assert!((tracker.summary().total_cost_usd - 0.5).abs() < 1e-6);
    assert_eq!(controller.kill_count(), 1);
    assert_eq!(controller.cancel_count(), 0);
    let events_so_far = drain_events(&mut events);
    assert_eq!(
        terminal_counts(&events_so_far),
        (0, 0, 1),
        "{events_so_far:?}"
    );
    assert!(
        !events_so_far
            .iter()
            .any(|event| matches!(event, SessionEvent::ResumeFailed { .. })),
        "{events_so_far:?}"
    );

    hub.send(SessionDriverEvent::Cost { delta_usd: 0.25 });
    wait_until(|| {
        manager
            .session_state(&id)
            .is_some_and(|state| (state.cost_usd - 0.75).abs() < 1e-6)
    })
    .await;
    let state = manager.session_state(&id).unwrap();
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some(storage_error.as_str()));
    assert!((tracker.summary().total_cost_usd - 0.75).abs() < 1e-6);
}

#[tokio::test]
async fn resume_attach_save_failure_kills_reports_resume_failed_and_resumes_others() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut first = saved_state("a-first", "fake");
    first.config.cancel_timeout_secs = 30;
    write_saved_state(&temp, &first);
    let mut second = saved_state("b-second", "fake");
    second.config.cancel_timeout_secs = 30;
    write_saved_state(&temp, &second);
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    let controller = FakeController::new();
    {
        let sessions_dir = sessions_dir.clone();
        let backup = backup.clone();
        *controller.on_kill.lock().unwrap() = Some(Box::new(move || {
            restore_sessions_dir(&sessions_dir, &backup);
        }));
    }
    let broken = Arc::new(AtomicBool::new(false));
    let hub = DriverHub::new(controller.clone());
    let sessions_dir_hook = sessions_dir.clone();
    let backup_hook = backup.clone();
    let broken_hook = broken.clone();
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub)
                .with_resume_handle()
                .with_on_resume(move || {
                    if !broken_hook.swap(true, Ordering::SeqCst) {
                        break_sessions_dir(&sessions_dir_hook, &backup_hook);
                    }
                }),
        ),
    );
    let mut events = capture_events(&manager);
    let resumed = tokio::time::timeout(Duration::from_secs(3), manager.resume_all())
        .await
        .expect("resume timed out");
    assert_eq!(
        resumed.len(),
        1,
        "one session must still resume: {resumed:?}"
    );
    let resumed_id = &resumed[0];
    let failed_id = if resumed_id == "a-first" {
        "b-second"
    } else {
        "a-first"
    };
    assert_eq!(
        manager.status(failed_id),
        Some(SessionStatus::Failed),
        "failed attach must end the session Failed"
    );
    let failed_state = manager.session_state(failed_id).unwrap();
    let storage_error = failed_state.error.expect("storage error on failed attach");
    assert!(!storage_error.is_empty());
    assert_eq!(controller.kill_count(), 1);
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(
        manager.status(resumed_id),
        Some(SessionStatus::Running),
        "the other stored session must still be resumed"
    );

    let events = drain_events(&mut events);
    let mut saw_resume_failed = false;
    let mut resume_attempted = 0;
    for event in &events {
        match event {
            SessionEvent::ResumeFailed { session_id, error } => {
                assert_eq!(session_id, failed_id);
                assert_eq!(error, &storage_error);
                saw_resume_failed = true;
            }
            SessionEvent::ResumeAttempted { .. } => resume_attempted += 1,
            _ => {}
        }
    }
    assert!(saw_resume_failed, "{events:?}");
    assert_eq!(resume_attempted, 2, "{events:?}");
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

#[tokio::test]
async fn resume_attach_save_failure_charges_reported_costs() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let mut saved = saved_state("resume-cost", "fake");
    saved.config.cancel_timeout_secs = 30;
    write_saved_state(&temp, &saved);
    let sessions_dir = default_session_dir(temp.path());
    let backup = temp.path().join("sessions-backup");
    let sessions_dir_hook = sessions_dir.clone();
    let backup_hook = backup.clone();
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub.clone())
                .with_resume_handle()
                .with_on_resume(move || break_sessions_dir(&sessions_dir_hook, &backup_hook))
                .with_resume_events(vec![
                    SessionDriverEvent::Progress {
                        payload: text_value("working"),
                        cost_delta_usd: 0.25,
                    },
                    SessionDriverEvent::Completed {
                        result: agent_result_with_cost(0.5),
                    },
                ]),
        ),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(10.0), 100);
    let tracker_resume = tracker.clone();
    let resumed = tokio::time::timeout(
        Duration::from_secs(3),
        manager.resume_all_with_context(SessionRunContext::new(
            None,
            Some(tracker_resume),
            None,
            None,
        )),
    )
    .await
    .expect("resume timed out");
    assert!(resumed.is_empty());
    let id = "resume-cost";
    let state = manager.session_state(id).unwrap();
    assert_eq!(state.status, SessionStatus::Failed);
    let storage_error = state.error.expect("storage error on failed attach");
    assert!(!storage_error.is_empty());
    assert!((state.cost_usd - 0.5).abs() < 1e-6, "{}", state.cost_usd);
    assert!((tracker.summary().total_cost_usd - 0.5).abs() < 1e-6);
    assert_eq!(controller.kill_count(), 1);
    assert_eq!(controller.cancel_count(), 0);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::ResumeFailed {
                session_id,
                error
            } if session_id == id && *error == storage_error
        )),
        "{events:?}"
    );

    hub.send_resume(SessionDriverEvent::Cost { delta_usd: 0.25 });
    wait_until(|| {
        manager
            .session_state(id)
            .is_some_and(|state| (state.cost_usd - 0.75).abs() < 1e-6)
    })
    .await;
    let state = manager.session_state(id).unwrap();
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some(storage_error.as_str()));
    assert!((tracker.summary().total_cost_usd - 0.75).abs() < 1e-6);
}

// ── R6: failures that are not stops keep their meaning ──────────────────────

#[tokio::test]
async fn driver_failure_without_stop_stays_failed() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let config = SessionConfig::new("s", "fake");
    let id = manager.spawn(config).await.unwrap();

    hub.send(SessionDriverEvent::Failed {
        error: "driver failed".to_string(),
    });
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert_eq!(state.error.as_deref(), Some("driver failed"));
    assert!(state.output.is_none());
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

struct FatalValidator;

#[async_trait]
impl Validator for FatalValidator {
    fn name(&self) -> &str {
        "fatal"
    }

    async fn validate(&self, _ctx: &VerificationContext) -> StageResult {
        StageResult {
            evidence: Vec::new(),
            contradictions: Vec::new(),
            fatal: true,
        }
    }
}

#[tokio::test]
async fn verification_failure_keeps_done_result_with_error_status() {
    let temp = tempfile::tempdir().unwrap();
    let mut engine = VerificationEngine::new();
    engine.add(Box::new(FatalValidator));
    let manager = Arc::new(
        SessionManager::new(default_session_dir(temp.path())).with_verification_engine(engine),
    );
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start_events(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.0),
            }]),
        ),
    );
    let mut events = capture_events(&manager);
    let id = manager
        .spawn(SessionConfig::new("s", "fake"))
        .await
        .unwrap();

    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Done);
    assert_eq!(state.error, None);
    let output = state.output.expect("verification failure must keep output");
    let Value::Record(fields) = output.value else {
        panic!("expected record output");
    };
    let Some(metadata) = fields.get("metadata") else {
        panic!("expected metadata in output");
    };
    let Value::Record(meta) = &metadata.value else {
        panic!("expected record metadata");
    };
    let Some(verification) = meta.get("verification") else {
        panic!("expected verification in metadata");
    };
    let Value::Record(verification) = &verification.value else {
        panic!("expected record verification");
    };
    let Some(status) = verification.get("status") else {
        panic!("expected verification status");
    };
    match &status.value {
        Value::Text(text) => assert_eq!(text, "error", "verification status must stay error"),
        other => panic!("expected text verification status, got {other:?}"),
    }
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (1, 0, 0), "{events:?}");
}

// ── Correction 5: executor sees own timeout and budget stops ────────────────

async fn run_program_with_session(
    source: &str,
    manager: Arc<SessionManager>,
) -> (Result<(), RuntimeError>, Vec<String>, bool) {
    let bus = EventBus::new_shared(None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let program = forge::parser::parse(source).unwrap();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_event_bus(bus)
        .with_session_manager(manager)
        .with_cost_tracker(CostTracker::new(Some(10.0), 100));
    let result = executor.run().await.map(|_| ());
    let outputs = executor.outputs();
    let hook_ran = hook_rx.try_recv().is_ok();
    (result, outputs, hook_ran)
}

async fn run_program_with_session_hooks(
    source: &str,
    manager: Arc<SessionManager>,
) -> (Result<(), RuntimeError>, Vec<String>, Vec<String>, bool) {
    let bus = EventBus::new_shared(None);
    let mut progress_rx = bus
        .write()
        .await
        .subscribe("SessionProgress", "progress-listener", None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let program = forge::parser::parse(source).unwrap();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_event_bus(bus)
        .with_session_manager(manager)
        .with_cost_tracker(CostTracker::new(Some(10.0), 100));
    let result = executor.run().await.map(|_| ());
    let outputs = executor.outputs();
    let mut progress = Vec::new();
    while let Ok(event) = progress_rx.try_recv() {
        progress.push(event.args[0].value.to_string());
    }
    let hook_ran = hook_rx.try_recv().is_ok();
    (result, outputs, progress, hook_ran)
}

#[tokio::test]
async fn failed_session_fails_expression_delivers_progress_and_try_or_uses_fallback() {
    let direct_src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" gives AgentResult on progress -> emit SessionProgress(it) on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let try_src = r#"
task review
  gives AgentResult
  do
    result = try session "s" agent "fake" prompt "p" gives AgentResult on progress -> emit SessionProgress(it) on complete -> emit SessionDone(it) or AgentResult(plan: "fallback", confidence: 0.0)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller);
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_events(vec![
            SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.0,
            },
            SessionDriverEvent::Failed {
                error: "adapter failed".to_string(),
            },
        ])),
    );

    let (result, outputs, progress, hook_ran) =
        run_program_with_session_hooks(direct_src, manager.clone()).await;
    let err = result.expect_err("a failed session must fail its session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "adapter failed"),
        "{err:?}"
    );
    assert!(outputs.is_empty(), "{outputs:?}");
    assert_eq!(progress, vec!["working"]);
    assert!(!hook_ran, "completion hook must not run");

    let (result, outputs, progress, hook_ran) =
        run_program_with_session_hooks(try_src, manager).await;
    result.expect("try ... or must catch a failed session");
    assert!(
        outputs.iter().any(|line| line.contains("fallback")),
        "{outputs:?}"
    );
    assert_eq!(progress, vec!["working"]);
    assert!(!hook_ran, "completion hook must not run");
}

#[tokio::test]
async fn cancelled_session_fails_expression_with_session_cancelled_and_delivers_progress() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" gives AgentResult on progress -> emit SessionProgress(it) on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller);
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_events(vec![
            SessionDriverEvent::Progress {
                payload: text_value("working"),
                cost_delta_usd: 0.0,
            },
            SessionDriverEvent::Cancelled,
        ])),
    );

    let (result, outputs, progress, hook_ran) = run_program_with_session_hooks(src, manager).await;
    let err = result.expect_err("a cancelled session must fail its session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "session cancelled"),
        "{err:?}"
    );
    assert!(outputs.is_empty(), "{outputs:?}");
    assert_eq!(progress, vec!["working"]);
    assert!(!hook_ran, "completion hook must not run");
}

#[tokio::test]
async fn cancel_during_program_fails_session_expression_with_session_cancelled() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    let hub_cancel = hub.clone();
    *controller.on_cancel.lock().unwrap() = Some(Box::new(move || {
        hub_cancel.send(SessionDriverEvent::Cancelled);
    }));
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));
    let mut events = capture_events(&manager);

    let bus = EventBus::new_shared(None);
    let mut hook_rx = bus
        .write()
        .await
        .subscribe("SessionDone", "hook-listener", None);
    let program = forge::parser::parse(src).unwrap();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_event_bus(bus)
        .with_session_manager(manager.clone())
        .with_cost_tracker(CostTracker::new(Some(10.0), 100));
    let task = tokio::spawn(async move {
        let result = executor.run().await.map(|_| ());
        (result, executor.outputs())
    });

    let id = wait_spawned(&mut events).await;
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
    manager.cancel(&id).unwrap();

    let (result, outputs) = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("program timed out")
        .unwrap();
    let err = result.expect_err("a cancelled session must fail its session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message == "session cancelled"),
        "{err:?}"
    );
    assert!(outputs.is_empty(), "{outputs:?}");
    assert!(hook_rx.try_recv().is_err(), "completion hook must not run");
}

#[tokio::test]
async fn progress_exhausting_run_budget_does_not_run_hook_while_stop_is_pending() {
    let src = r#"
task probe
  gives Number
  do
    say "HOOK EVALUATED"
    give 1

task review
  gives Text
  do
    result = session "s" agent "fake" prompt "p" on progress -> emit SessionProgress(probe())
    give result

fn main
  say review()
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let cancel_gate = Gate::new();
    *controller.cancel_gate.lock().unwrap() = Some(cancel_gate.clone());
    let hub = DriverHub::new(controller.clone());
    let hub_cancel = hub.clone();
    *controller.on_cancel.lock().unwrap() = Some(Box::new(move || {
        hub_cancel.send(SessionDriverEvent::Cancelled);
    }));
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(0.25), 100);
    let program = forge::parser::parse(src).unwrap();
    let executor = TaskExecutor::new(program, mock_registry(), Some(Tracer::with_capture()))
        .with_event_bus(EventBus::new_shared(None))
        .with_session_manager(manager.clone())
        .with_cost_tracker(tracker.clone());
    let task = tokio::spawn(async move {
        let result = executor.run().await.map(|_| ());
        (result, executor.outputs())
    });

    let _id = wait_spawned(&mut events).await;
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
    hub.send(SessionDriverEvent::Progress {
        payload: text_value("working"),
        cost_delta_usd: 0.25,
    });
    cancel_gate.entered().await;
    assert!(tracker.is_latched_exhausted());
    // Let the executor consume the progress event while the stop is still
    // blocked in request_cancel and the session has not ended.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    cancel_gate.release();

    let (result, outputs) = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("program timed out")
        .unwrap();
    let err = result.expect_err("a run budget stop must fail the session expression");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "{err:?}"
    );
    assert!(
        outputs.is_empty(),
        "progress hook must not run after the run budget latch: {outputs:?}"
    );
}

struct AlwaysContradicted;

#[async_trait]
impl Validator for AlwaysContradicted {
    fn name(&self) -> &str {
        "contradiction"
    }

    async fn validate(&self, _ctx: &VerificationContext) -> StageResult {
        StageResult {
            evidence: Vec::new(),
            contradictions: vec![Contradiction::new(
                Claim::new(
                    ClaimKind::Other,
                    "claim",
                    0.9,
                    ConfidenceSource::Deterministic,
                ),
                Evidence::new(
                    EvidenceKind::Other,
                    "contradicting evidence",
                    EvidencePolarity::Contradicts,
                    0.9,
                ),
                ContradictionSeverity::High,
            )],
            fatal: false,
        }
    }
}

#[tokio::test]
async fn done_session_with_contradiction_keeps_output_and_runs_complete() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let mut engine = VerificationEngine::new();
    engine.add(Box::new(AlwaysContradicted));
    let manager = Arc::new(
        SessionManager::new(default_session_dir(temp.path())).with_verification_engine(engine),
    );
    let controller = FakeController::new();
    let hub = DriverHub::new(controller);
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start_events(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.0),
            }]),
        ),
    );

    let (result, outputs, _, hook_ran) = run_program_with_session_hooks(src, manager).await;
    result.expect("a done session with a contradiction stays unchanged");
    assert!(
        outputs.iter().any(|line| line.contains("done")),
        "{outputs:?}"
    );
    assert!(hook_ran, "completion hook must run for a done session");
}

#[tokio::test]
async fn timeout_stop_fails_session_expression_and_try_or_uses_fallback() {
    let direct_src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" timeout 0s gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let try_src = r#"
task review
  gives AgentResult
  do
    result = try session "s" agent "fake" prompt "p" timeout 0s gives AgentResult on complete -> emit SessionDone(it) or AgentResult(plan: "fallback", confidence: 0.0)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    let hub_cancel = hub.clone();
    *controller.on_cancel.lock().unwrap() = Some(Box::new(move || {
        hub_cancel.send(SessionDriverEvent::Cancelled);
    }));
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));

    let (result, outputs, hook_ran) = run_program_with_session(direct_src, manager.clone()).await;
    let err = result.expect_err("timeout stop must fail the session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message.contains("session timed out after 0s")),
        "{err:?}"
    );
    assert!(outputs.is_empty());
    assert!(!hook_ran, "completion hook must not run");

    let (result, outputs, hook_ran) = run_program_with_session(try_src, manager).await;
    result.expect("try ... or must catch a session timeout stop");
    assert!(
        outputs.iter().any(|line| line.contains("fallback")),
        "{outputs:?}"
    );
    assert!(!hook_ran, "completion hook must not run");
}

#[tokio::test]
async fn own_budget_stop_fails_session_expression_and_try_or_uses_fallback() {
    let direct_src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" budget 2 gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let try_src = r#"
task review
  gives AgentResult
  do
    result = try session "s" agent "fake" prompt "p" budget 2 gives AgentResult on complete -> emit SessionDone(it) or AgentResult(plan: "fallback", confidence: 0.0)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller);
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_events(vec![
            SessionDriverEvent::Cost { delta_usd: 3.0 },
            SessionDriverEvent::Completed {
                result: agent_result_with_cost(0.0),
            },
        ])),
    );

    let (result, outputs, hook_ran) = run_program_with_session(direct_src, manager.clone()).await;
    let err = result.expect_err("own budget stop must fail the session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message.contains("session budget exceeded")),
        "{err:?}"
    );
    assert!(outputs.is_empty());
    assert!(!hook_ran, "completion hook must not run");

    let (result, outputs, hook_ran) = run_program_with_session(try_src, manager).await;
    result.expect("try ... or must catch a session own budget stop");
    assert!(
        outputs.iter().any(|line| line.contains("fallback")),
        "{outputs:?}"
    );
    assert!(!hook_ran, "completion hook must not run");
}

// ── Correction 2: own budget on the final cost ──────────────────────────────

#[tokio::test]
async fn own_budget_final_cost_exceeded_ends_failed_and_charges_once() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start_events(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(2.0),
            }]),
        ),
    );
    let mut events = capture_events(&manager);
    let tracker = CostTracker::new(Some(10.0), 100);
    let mut config = SessionConfig::new("s", "fake");
    config.budget_usd = Some(1.0);
    config.cancel_timeout_secs = 0;
    let manager_run = manager.clone();
    let tracker_run = tracker.clone();
    let task = tokio::spawn(async move {
        manager_run
            .run_to_completion_owned(
                config,
                Vec::new(),
                SessionRunContext::new(None, Some(tracker_run), None, None),
            )
            .await
    });
    let id = wait_spawned(&mut events).await;
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run timed out")
        .unwrap();
    match result {
        Err(SessionRunError::Other(message)) => {
            assert_eq!(message, "session budget exceeded: spent $2.0000 of $1.0000")
        }
        other => panic!("expected own budget error, got {other:?}"),
    }
    let state = wait_terminal(&manager, &id).await;
    assert_eq!(state.status, SessionStatus::Failed);
    assert!(state.budget_exceeded);
    assert_eq!(
        state.error.as_deref(),
        Some("session budget exceeded: spent $2.0000 of $1.0000")
    );
    assert!(state.output.is_none());
    assert_eq!(state.cost_usd, 2.0_f32);
    assert_eq!(tracker.summary().total_cost_usd, 2.0_f32);
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
}

#[tokio::test]
async fn own_budget_final_cost_exceeded_fails_session_expression_and_try_or_uses_fallback() {
    let direct_src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" budget 1 gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let try_src = r#"
task review
  gives AgentResult
  do
    result = try session "s" agent "fake" prompt "p" budget 1 gives AgentResult on complete -> emit SessionDone(it) or AgentResult(plan: "fallback", confidence: 0.0)
    give result

fn main
  result = review()
  say result.plan
"#;
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller);
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start_events(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(2.0),
            }]),
        ),
    );

    let (result, outputs, hook_ran) = run_program_with_session(direct_src, manager.clone()).await;
    let err = result.expect_err("own budget final cost must fail the session expression");
    assert!(
        matches!(err, RuntimeError::FlowError(ref message) if message.contains("session budget exceeded")),
        "{err:?}"
    );
    assert!(outputs.is_empty());
    assert!(!hook_ran, "completion hook must not run");

    let (result, outputs, hook_ran) = run_program_with_session(try_src, manager).await;
    result.expect("try ... or must catch a session own budget final cost");
    assert!(
        outputs.iter().any(|line| line.contains("fallback")),
        "{outputs:?}"
    );
    assert!(!hook_ran, "completion hook must not run");
}

#[tokio::test]
async fn own_budget_final_cost_at_limit_stays_done() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver(
        "fake",
        Arc::new(
            ScriptedDriver::new(hub).with_start_events(vec![SessionDriverEvent::Completed {
                result: agent_result_with_cost(1.0),
            }]),
        ),
    );
    let mut events = capture_events(&manager);
    let mut config = SessionConfig::new("s", "fake");
    config.budget_usd = Some(1.0);
    config.cancel_timeout_secs = 0;
    let state = manager
        .run_to_completion_owned(config, Vec::new(), SessionRunContext::default())
        .await
        .expect("exactly at the own budget must complete");
    assert_eq!(state.status, SessionStatus::Done);
    assert!(!state.budget_exceeded);
    assert_eq!(state.error, None);
    assert!(state.output.is_some());
    assert_eq!(state.cost_usd, 1.0_f32);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (1, 0, 0), "{events:?}");

    let src = r#"
task review
  gives AgentResult
  do
    result = session "s" agent "fake" prompt "p" budget 1 gives AgentResult on complete -> emit SessionDone(it)
    give result

fn main
  result = review()
  say result.plan
"#;
    let (result, outputs, hook_ran) = run_program_with_session(src, manager).await;
    result.expect("exactly at the own budget must complete the expression");
    assert!(
        outputs.iter().any(|line| line.contains("done")),
        "{outputs:?}"
    );
    assert!(hook_ran, "completion hook must run at the limit");
    assert_eq!(controller.cancel_count(), 0);
    assert_eq!(controller.kill_count(), 0);
}

#[tokio::test]
async fn stop_for_exit_kills_live_sessions_and_keeps_state_running() {
    let temp = tempfile::tempdir().unwrap();
    let tracer = Tracer::with_capture();
    let manager = new_manager_with_tracer(&temp, tracer.clone());
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub.clone())));
    let mut events = capture_events(&manager);
    let id = manager
        .spawn(SessionConfig::new("s", "fake"))
        .await
        .unwrap();
    let state_path = default_session_dir(temp.path()).join(format!("{id}.json"));
    let before = fs::read(&state_path).unwrap();

    manager.stop_for_exit().await;

    assert_eq!(controller.kill_count(), 1);
    assert_eq!(
        serde_json::from_slice::<SessionState>(&fs::read(&state_path).unwrap())
            .unwrap()
            .status,
        SessionStatus::Running
    );
    assert_eq!(fs::read(&state_path).unwrap(), before);
    let log_before = tracer.captured_log().len();

    hub.send(SessionDriverEvent::Progress {
        payload: text_value("late"),
        cost_delta_usd: 0.0,
    });
    hub.send(SessionDriverEvent::Completed {
        result: text_value("late success"),
    });
    hub.send(SessionDriverEvent::Failed {
        error: "late failure".to_string(),
    });
    hub.close_events();
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }

    assert_eq!(
        serde_json::from_slice::<SessionState>(&fs::read(&state_path).unwrap())
            .unwrap()
            .status,
        SessionStatus::Running
    );
    assert_eq!(fs::read(&state_path).unwrap(), before);
    assert_eq!(tracer.captured_log().len(), log_before);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 0), "{events:?}");
    assert_eq!(controller.kill_count(), 1);

    let files_before = fs::read_dir(default_session_dir(temp.path()))
        .unwrap()
        .count();
    let err = manager
        .spawn(SessionConfig::new("new", "fake"))
        .await
        .expect_err("a new session after stop_for_exit must be refused");
    assert!(err.contains("stopping for exit"), "{err}");
    assert_eq!(
        fs::read_dir(default_session_dir(temp.path()))
            .unwrap()
            .count(),
        files_before,
        "a refused spawn must not write a session file"
    );
}

#[tokio::test]
async fn stop_for_exit_kills_handle_that_arrives_after_start_returns() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    let gate = Gate::new();
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver::new(hub).with_start_gate(gate.clone())),
    );
    let mut events = capture_events(&manager);
    let spawn_task = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.spawn(SessionConfig::new("late", "fake")).await })
    };

    gate.entered().await;
    manager.stop_for_exit().await;
    gate.release();
    let result = spawn_task.await.unwrap();
    assert!(
        result.is_err(),
        "a late handle must not attach after stop_for_exit: {result:?}"
    );
    assert_eq!(controller.kill_count(), 1);
    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (0, 0, 0), "{events:?}");
    let states = fs::read_dir(default_session_dir(temp.path())).unwrap();
    for entry in states.flatten() {
        let state: SessionState =
            serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap();
        assert_eq!(state.status, SessionStatus::Starting);
    }
}

#[tokio::test]
async fn stop_for_exit_cancels_session_with_accepted_stop_and_keeps_other_running() {
    let temp = tempfile::tempdir().unwrap();
    let manager = new_manager(&temp);
    let controller = FakeController::new();
    let hub = DriverHub::new(controller.clone());
    manager.register_driver("fake", Arc::new(ScriptedDriver::new(hub)));

    let mut cancelled_config = SessionConfig::new("cancelled", "fake");
    cancelled_config.cancel_timeout_secs = 30;
    let cancelled_id = manager.spawn(cancelled_config).await.unwrap();
    let running_id = manager
        .spawn(SessionConfig::new("running", "fake"))
        .await
        .unwrap();
    let sessions_dir = default_session_dir(temp.path());
    let cancelled_path = sessions_dir.join(format!("{cancelled_id}.json"));
    let running_path = sessions_dir.join(format!("{running_id}.json"));
    let running_before = fs::read(&running_path).unwrap();

    manager.cancel(&cancelled_id).unwrap();
    wait_until(|| controller.cancel_count() == 1).await;
    let cancelled_before: SessionState =
        serde_json::from_str(&fs::read_to_string(&cancelled_path).unwrap()).unwrap();
    assert_eq!(cancelled_before.status, SessionStatus::Running);

    manager.stop_for_exit().await;

    let cancelled_after: SessionState =
        serde_json::from_str(&fs::read_to_string(&cancelled_path).unwrap()).unwrap();
    assert_eq!(cancelled_after.status, SessionStatus::Cancelled);
    assert_eq!(fs::read(&running_path).unwrap(), running_before);
    let running_after: SessionState =
        serde_json::from_str(&fs::read_to_string(&running_path).unwrap()).unwrap();
    assert_eq!(running_after.status, SessionStatus::Running);
}

#[cfg(unix)]
struct PidFileGuard(std::path::PathBuf);

#[cfg(unix)]
impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if let Ok(text) = fs::read_to_string(&self.0) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn forge_run_stops_running_session_process_and_keeps_state_running() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("adapters/bash-agent")).unwrap();
    fs::write(
        root.join("adapters/bash-agent/ADAPTER.toml"),
        "[adapter]\nname = \"bash-agent\"\ncommand = \"sh\"\nargs = [\"agent.sh\"]\nprompt_delivery = \"stdin\"\noutput_format = \"text\"\n",
    )
    .unwrap();
    fs::write(
        root.join("agent.sh"),
        "#!/bin/sh\necho $$ > agent.pid\nexec sleep 600\n",
    )
    .unwrap();
    fs::write(
        root.join("race.forge"),
        r#"flow race
  gives Text

  stage wait_session
    result = session "slow" agent "bash-agent" prompt "hello"
    when result.sure -> give "done"
    else -> give "fallback"

  stage fail
    exec "i=0; while [ ! -f agent.pid ] && [ $i -lt 500 ]; do i=$((i + 1)); sleep 0.01; done"
    broken = 1 / 0
    give broken

fn main
  say race()
"#,
    )
    .unwrap();

    let _guard = PidFileGuard(root.join("agent.pid"));
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .arg("run")
        .arg("race.forge")
        .current_dir(root)
        .kill_on_drop(true)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE");
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .expect("forge run timed out")
        .expect("failed to execute forge binary");

    let pid: i32 = fs::read_to_string(root.join("agent.pid"))
        .unwrap_or_else(|e| {
            panic!(
                "agent pid file missing: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
        .trim()
        .parse()
        .expect("agent pid is a number");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let gone = unsafe { libc::kill(pid, 0) };
    assert_eq!(gone, -1, "agent process {pid} still exists");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "agent process {pid} was not reaped"
    );
    let sessions_dir = default_session_dir(root);
    let states: Vec<SessionState> = fs::read_dir(&sessions_dir)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .map(|entry| serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap())
        .collect();
    assert_eq!(states.len(), 1, "{states:?}");
    assert_eq!(states[0].status, SessionStatus::Running, "{:?}", states[0]);
}
