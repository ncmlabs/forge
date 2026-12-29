// Session stop ordering and terminal-state rules (#763).
// Scripted drivers and controllers only: channels for ordering, paused time
// for deadlines, no network and no sleeps.

use std::collections::HashMap;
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
use forge::runtime::verification_engine::{
    StageResult, Validator, VerificationContext, VerificationEngine,
};
use forge::tracer::Tracer;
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
    for _ in 0..100_000 {
        if cond() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("condition not reached");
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
}

impl DriverHub {
    fn new(controller: Arc<FakeController>) -> Arc<Self> {
        Arc::new(Self {
            controller,
            start_txs: Mutex::new(Vec::new()),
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
}

struct ScriptedDriver {
    hub: Arc<DriverHub>,
    start_events: Vec<SessionDriverEvent>,
}

impl ScriptedDriver {
    fn new(hub: Arc<DriverHub>) -> Self {
        Self {
            hub,
            start_events: Vec::new(),
        }
    }

    fn with_start_events(mut self, events: Vec<SessionDriverEvent>) -> Self {
        self.start_events = events;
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
        Ok(None)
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

    let events = drain_events(&mut events);
    assert_eq!(terminal_counts(&events), (1, 0, 0), "{events:?}");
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
