//! Session stop and worktree removal acceptance test (#904).
//!
//! Runs in its own test binary because it stops the process-wide session
//! managers, as `forge serve` does on a program stop: a slow session stop
//! must not keep the owner stop from running, and a worktree removal that a
//! session end schedules under the owner must still be awaited before the
//! stop returns.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::executor::{stop_program_work, RunFuture, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::process_group;
use forge::runtime::sandbox::{create_worktree, WorkDir};
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionController, SessionDriver, SessionDriverEvent,
    SessionManager, SessionRuntimeHandle, SessionState,
};
use forge::runtime::task_owner::RunOwner;
use tokio::sync::{mpsc, Notify};

const LIMIT: Duration = Duration::from_secs(10);

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn empty_registry() -> SharedInstanceRegistry {
    Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()))
}

/// A session controller whose force kill reports that it started and then
/// waits until the test releases it.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_session_stop_and_worktree_removal_share_one_limit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    run_git(&root, &["init", "-q"]);
    run_git(
        &root,
        &["config", "user.email", "forge-test@example.invalid"],
    );
    run_git(&root, &["config", "user.name", "forge test"]);
    std::fs::write(root.join("seed.txt"), "seed").expect("seed file");
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-q", "-m", "seed"]);
    std::env::set_current_dir(&root).expect("enter repo dir");

    let owner = RunOwner::new();
    let registry = empty_registry();
    let worktree = create_worktree("904-stop-concurrent")
        .await
        .expect("create the worktree");
    let worktree_path = worktree.path().to_path_buf();
    let lease = WorkDir::worktree(worktree);
    let (executor, mut stop) = TaskExecutor::new(
        parse_program("fn main\n  say \"done\"\n"),
        mock_providers(),
        None,
    )
    .with_stdout_echo(false)
    .with_run_owner(owner.clone())
    .with_instance_registry(registry.clone())
    .with_working_dir(lease.clone())
    .prepare_run();
    drop(executor);
    stop.sessions = true;

    // Removing this owned instance from the registry is how the test sees
    // that the owner stop has begun while the session stop is still waiting.
    let owned_id = registry.write().await.register("held", None);
    assert!(owner.own_instance(owned_id));

    // A running process in the worktree keeps its removal waiting until the
    // test lets the process exit.
    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "sleep 60"]).current_dir(&worktree_path);
    let mut process = process_group::start(&mut command).expect("start worktree process");

    // The session holds the last worktree lease and its kill waits for the
    // test, so the session stop stays slow.
    let manager = SessionManager::new(default_session_dir(&root));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    manager.register_driver(
        "gated",
        Arc::new(GatedDriver {
            controller: Arc::new(GatedKillController {
                started: started_tx,
                release: release.clone(),
            }),
        }),
    );
    let mut config = SessionConfig::new("review", "gated");
    config.cancel_timeout_secs = 60;
    config.working_dir = Some(lease);
    let session_id = manager.spawn(config).await.expect("spawn the session");
    manager.cancel(&session_id).expect("accept the stop");

    let mut stop_task = tokio::spawn(async move {
        let mut no_run: Option<RunFuture<'static>> = None;
        stop_program_work(&stop, LIMIT, &mut no_run).await
    });
    tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("the session stop must start its kill")
        .expect("the kill started signal");

    let owner_stopped_while_session_waited = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if registry.read().await.get(&owned_id).is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();

    release.notify_one();
    let stop_returned_before_removal =
        tokio::time::timeout(Duration::from_millis(500), &mut stop_task)
            .await
            .is_ok();

    // Let the process exit: the worktree removal cleanup can now finish.
    process.kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), process.wait())
        .await
        .expect("the worktree process must exit");
    let clean = tokio::time::timeout(LIMIT, &mut stop_task)
        .await
        .expect("the stop must return")
        .expect("stop task join");

    assert!(
        owner_stopped_while_session_waited,
        "the owner stop must run while the slow session stop waits on its kill"
    );
    assert!(
        !stop_returned_before_removal,
        "the stop must not return while the worktree removal cleanup is still running"
    );
    assert!(clean, "the stop must end cleanly within its limit");
    assert!(
        !worktree_path.exists(),
        "the worktree removal scheduled by the session end must be awaited"
    );
}
