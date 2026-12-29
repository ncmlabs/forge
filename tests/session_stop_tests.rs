// Session stop ordering and terminal-state rules (#763).
// Scripted drivers and controllers only: channels for ordering, paused time
// for deadlines, no network and no sleeps.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionController, SessionDriver, SessionDriverEvent,
    SessionEvent, SessionListener, SessionManager, SessionRuntimeHandle, SessionState,
};
use tokio::sync::{mpsc, Notify};

fn new_manager(temp: &tempfile::TempDir) -> Arc<SessionManager> {
    Arc::new(SessionManager::new(default_session_dir(temp.path())))
}

#[allow(dead_code)]
fn capture_events(manager: &Arc<SessionManager>) -> mpsc::UnboundedReceiver<SessionEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let listener: SessionListener = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    manager.add_listener(listener);
    rx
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
}

struct ScriptedDriver {
    hub: Arc<DriverHub>,
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        let (tx, rx) = mpsc::unbounded_channel();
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
    manager.register_driver("fake", Arc::new(ScriptedDriver { hub }));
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
