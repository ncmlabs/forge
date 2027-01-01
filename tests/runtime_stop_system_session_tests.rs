//! System stop and session stop concurrency acceptance test (#904): the
//! session stop starts together with the awaited system stop under the same
//! deadline, so an awaited system cannot leave the sessions no time.

#![cfg(unix)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::executor::{stop_program_work, RunFuture, TaskExecutor};
use forge::runtime::session_manager::{
    SessionConfig, SessionController, SessionDriver, SessionDriverEvent, SessionManager,
    SessionRuntimeHandle, SessionState,
};
use tokio::sync::{mpsc, Notify};

const LIMIT: Duration = Duration::from_secs(3);

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

struct GatedKillController {
    started: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl SessionController for GatedKillController {
    async fn request_cancel(&self) -> Result<(), String> {
        Ok(())
    }

    async fn force_kill(&self) -> Result<(), String> {
        let _ = self.started.send(());
        self.release.notified().await;
        Ok(())
    }
}

struct GatedDriver {
    controller: Arc<GatedKillController>,
}

#[async_trait]
impl SessionDriver for GatedDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        let (tx, rx) = mpsc::unbounded_channel::<SessionDriverEvent>();
        tokio::spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        Ok(SessionRuntimeHandle {
            external_session_id: None,
            process_id: None,
            events: rx,
            controller: self.controller.clone(),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        Ok(None)
    }
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_stop_starts_with_an_awaited_system_stop_not_after_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = r#"agent worker
  on start
    say "ok"

system demo
  use
    w: worker
"#;
    let (executor, mut stop) = TaskExecutor::new(parse_program(source), mock_providers(), None)
        .with_stdout_echo(false)
        .prepare_run();
    assert!(
        stop.system.is_some(),
        "prepare_run must carry the system shutdown request"
    );
    drop(executor);
    stop.sessions = true;

    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let kill_release = Arc::new(Notify::new());
    let controller = Arc::new(GatedKillController {
        started: started_tx,
        release: kill_release.clone(),
    });
    let manager = SessionManager::new(dir.path().join("sessions"));
    manager.register_driver("gated", Arc::new(GatedDriver { controller }));
    let _session = manager
        .spawn(SessionConfig::new("s", "gated"))
        .await
        .expect("spawn the session");

    let run_dropped = Arc::new(AtomicBool::new(false));
    let run_release = Arc::new(Notify::new());
    let flag = DropFlag(run_dropped.clone());
    let release = run_release.clone();
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _flag = flag;
        release.notified().await;
        Ok(())
    }));

    let mut stop_task =
        tokio::spawn(async move { stop_program_work(&stop, LIMIT, &mut run).await });
    let started = tokio::time::timeout(Duration::from_secs(10), started_rx.recv())
        .await
        .expect("the session stop did not begin");
    assert!(started.is_some(), "the session kill channel closed");
    let dropped_before_kill_released = run_dropped.load(Ordering::SeqCst);

    run_release.notify_one();
    kill_release.notify_one();
    let clean = tokio::time::timeout(Duration::from_secs(10), &mut stop_task)
        .await
        .expect("the stop did not return after the releases")
        .expect("stop task panicked");

    assert!(
        !dropped_before_kill_released,
        "the session stop must begin while the awaited system run is still waiting, not after the deadline dropped it"
    );
    assert!(clean, "the stop must end cleanly within its limit");
}
