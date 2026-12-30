// #643 slice 1: opening the default session manager is separate from
// resuming, so stop_program_work sees and stops a session resumed by a future
// that is dropped in the middle of resume.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::runtime::executor::{
    open_default_sessions_if_present, resume_default_sessions, stop_program_work, ProgramStop,
    RunFuture,
};
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionController, SessionDriver, SessionDriverEvent,
    SessionRunContext, SessionRuntimeHandle, SessionState, SessionStatus,
};
use tokio::sync::{mpsc, Notify};

struct CwdGuard(PathBuf);

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[derive(Default)]
struct RecordingController {
    kills: AtomicUsize,
}

#[async_trait]
impl SessionController for RecordingController {
    async fn request_cancel(&self) -> Result<(), String> {
        Ok(())
    }

    async fn force_kill(&self) -> Result<(), String> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn runtime_keepalive(controller: Arc<RecordingController>) -> SessionRuntimeHandle {
    let (tx, rx) = mpsc::unbounded_channel::<SessionDriverEvent>();
    tokio::spawn(async move {
        let _tx = tx;
        std::future::pending::<()>().await;
    });
    SessionRuntimeHandle {
        external_session_id: Some("resumed".to_string()),
        process_id: Some(42),
        events: rx,
        controller,
    }
}

struct GateDriver {
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
    calls: AtomicUsize,
    controllers: Arc<Mutex<Vec<Arc<RecordingController>>>>,
    order: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SessionDriver for GateDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        Err("start is unused".to_string())
    }

    async fn resume(&self, state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        self.order.lock().unwrap().push(state.id.clone());
        if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
            let _ = self.entered.send(());
            self.release.notified().await;
        }
        let controller = Arc::new(RecordingController::default());
        self.controllers.lock().unwrap().push(controller.clone());
        Ok(Some(runtime_keepalive(controller)))
    }
}

fn saved_state(id: &str) -> SessionState {
    let now = chrono::Utc::now();
    SessionState {
        id: id.to_string(),
        config: SessionConfig::new("saved", "fake"),
        status: SessionStatus::Running,
        external_session_id: Some(format!("old-{id}")),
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

#[tokio::test]
async fn stop_program_work_during_resume_kills_the_resumed_session_and_keeps_it_resumable() {
    let old_cwd = std::env::current_dir().unwrap();
    let _cwd = CwdGuard(old_cwd);

    let empty = tempfile::tempdir().unwrap();
    std::env::set_current_dir(empty.path()).unwrap();
    assert!(
        open_default_sessions_if_present(None).is_none(),
        "an absent sessions directory must open no manager"
    );
    assert!(
        !default_session_dir(empty.path()).exists(),
        "opening must not create the sessions directory"
    );

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    std::env::set_current_dir(&root).unwrap();
    let sessions_dir = default_session_dir(&root);
    fs::create_dir_all(&sessions_dir).unwrap();
    for id in ["s1", "s2"] {
        fs::write(
            sessions_dir.join(format!("{id}.json")),
            serde_json::to_vec_pretty(&saved_state(id)).unwrap(),
        )
        .unwrap();
    }

    let manager = open_default_sessions_if_present(None).expect("sessions directory exists");
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let controllers = Arc::new(Mutex::new(Vec::new()));
    let order = Arc::new(Mutex::new(Vec::new()));
    manager.register_driver(
        "fake",
        Arc::new(GateDriver {
            entered: entered_tx,
            release: release.clone(),
            calls: AtomicUsize::new(0),
            controllers: controllers.clone(),
            order: order.clone(),
        }),
    );

    let resume_manager = manager.clone();
    let resume_task = tokio::spawn(async move {
        resume_default_sessions(&resume_manager, SessionRunContext::default()).await;
    });
    tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
        .await
        .expect("the second resume must begin")
        .expect("driver entered");
    resume_task.abort();
    let _ = resume_task.await;

    let order = order.lock().unwrap().clone();
    assert_eq!(order.len(), 2, "both sessions must have entered resume");
    let resumed_id = order[0].clone();
    let pending_id = order[1].clone();

    let mut run: Option<RunFuture<'static>> = None;
    let stop = ProgramStop {
        sessions: true,
        ..ProgramStop::default()
    };
    let clean = stop_program_work(&stop, Duration::from_secs(5), &mut run).await;
    assert!(clean, "the session stop must be clean");
    let controllers = controllers.lock().unwrap();
    assert_eq!(
        controllers.len(),
        1,
        "only the first session must have resumed before the drop"
    );
    assert_eq!(
        controllers[0].kills.load(Ordering::SeqCst),
        1,
        "the stop must end the session process already resumed"
    );

    for id in [&resumed_id, &pending_id] {
        let state: SessionState = serde_json::from_str(
            &fs::read_to_string(sessions_dir.join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            state.status,
            SessionStatus::Running,
            "{id} must stay resumable after the stop"
        );
    }
}
