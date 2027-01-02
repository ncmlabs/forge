//! Real-process session stop checks for process groups (#643).
//!
//! A session starts in its own process group. Cancel and timeout send SIGINT
//! to the group first, wait `cancel_timeout_secs`, then escalate to SIGKILL.
//! When a stop was requested, a leader that exits on SIGINT must not leave a
//! child that ignored SIGINT behind.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge::runtime::adapter_loader::generic_fallback_adapter;
use forge::runtime::session_adapter::ConfigDrivenDriver;
use forge::runtime::session_manager::{
    default_session_dir, SessionConfig, SessionManager, SessionStatus,
};

const LIMIT: Duration = Duration::from_secs(10);

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn shell_adapter(script: &str) -> forge::runtime::adapter_loader::AdapterConfig {
    let mut adapter = generic_fallback_adapter("shell");
    adapter.command = "/bin/sh".to_string();
    adapter.args = vec!["-c".to_string(), script.to_string()];
    adapter
}

fn manager_with_script(temp: &tempfile::TempDir, script: &str) -> Arc<SessionManager> {
    let manager = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    manager.register_driver(
        "shell",
        Arc::new(ConfigDrivenDriver::new(shell_adapter(script))),
    );
    manager
}

async fn wait_for_file(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < LIMIT,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_pid(path: &Path) -> i32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                return pid;
            }
        }
        assert!(
            start.elapsed() < LIMIT,
            "timed out waiting for pid in {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn assert_gone(pids: &[i32]) {
    let start = Instant::now();
    loop {
        let remaining: Vec<i32> = pids.iter().copied().filter(|pid| alive(*pid)).collect();
        if remaining.is_empty() {
            return;
        }
        assert!(
            start.elapsed() < LIMIT,
            "processes still alive (or zombie): {remaining:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct PidFileGuard {
    files: Vec<PathBuf>,
    armed: bool,
}

impl PidFileGuard {
    fn new(files: &[&Path]) -> Self {
        Self {
            files: files.iter().map(|path| path.to_path_buf()).collect(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut pids = Vec::new();
        for file in &self.files {
            if let Ok(text) = std::fs::read_to_string(file) {
                pids.extend(
                    text.split_whitespace()
                        .filter_map(|p| p.parse::<i32>().ok()),
                );
            }
        }
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

/// Leader exits on SIGINT and leaves a child that ignores SIGINT.
fn leader_exits_child_ignores_script(child_pid: &Path, leader_pid: &Path, ready: &Path) -> String {
    format!(
        r#"sh -c 'trap "" INT; echo $$ > "$1"; while :; do sleep 60; done' sh {child} &
trap 'exit 130' INT
i=0
while [ ! -s {child} ]; do
  i=$((i + 1))
  [ "$i" -ge 500 ] && exit 9
  sleep 0.01
done
echo $$ > {leader}
touch {ready}
while :; do sleep 60; done
"#,
        child = shell_quote(child_pid),
        leader = shell_quote(leader_pid),
        ready = shell_quote(ready),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_timeout_kill_a_child_that_ignores_sigint() {
    for timeout in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let child_path = temp.path().join("child.pid");
        let leader_path = temp.path().join("leader.pid");
        let ready_path = temp.path().join("ready");
        let script = leader_exits_child_ignores_script(&child_path, &leader_path, &ready_path);
        let manager = manager_with_script(&temp, &script);

        let mut config = SessionConfig::new("stop", "shell");
        config.cancel_timeout_secs = 2;
        if timeout {
            config.timeout_secs = Some(1);
        }
        let mut guard = PidFileGuard::new(&[&child_path, &leader_path]);
        let id = manager.spawn(config).await.expect("spawn session");
        wait_for_file(&ready_path).await;
        let child = wait_for_pid(&child_path).await;
        let leader = wait_for_pid(&leader_path).await;
        if !timeout {
            manager.cancel(&id).expect("cancel session");
        }
        let state = manager.wait(&id).await.expect("wait session");

        assert_eq!(
            state.status,
            SessionStatus::Cancelled,
            "timeout={timeout} state={state:?}"
        );
        if timeout {
            assert_eq!(
                state.error.as_deref(),
                Some("session timed out after 1s"),
                "state={state:?}"
            );
        }
        assert_gone(&[leader, child]).await;
        guard.disarm();
    }
}

/// An agent that handles SIGINT by writing a file and exiting cleanly.
/// It sleeps in short steps: a shell runs its trap only after the foreground
/// command, and a signal before `sleep` starts does not end that `sleep`.
fn writes_marker_in_trap_script(pid_path: &Path, marker: &Path, ready: &Path) -> String {
    format!(
        r#"trap 'sleep 0.5; echo done > {marker}; exit 0' INT
echo $$ > {pid}
touch {ready}
while :; do sleep 0.1; done
"#,
        marker = shell_quote(marker),
        pid = shell_quote(pid_path),
        ready = shell_quote(ready),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_timeout_wait_for_a_graceful_sigint_handler() {
    for timeout in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("agent.pid");
        let marker = temp.path().join("handled");
        let ready_path = temp.path().join("ready");
        let script = writes_marker_in_trap_script(&pid_path, &marker, &ready_path);
        let manager = manager_with_script(&temp, &script);

        let mut config = SessionConfig::new("graceful", "shell");
        config.cancel_timeout_secs = 2;
        if timeout {
            config.timeout_secs = Some(1);
        }
        let mut guard = PidFileGuard::new(&[&pid_path]);
        let id = manager.spawn(config).await.expect("spawn session");
        wait_for_file(&ready_path).await;
        let pid = wait_for_pid(&pid_path).await;
        if !timeout {
            manager.cancel(&id).expect("cancel session");
        }
        let state = manager.wait(&id).await.expect("wait session");
        if timeout {
            assert_eq!(state.status, SessionStatus::Cancelled, "state={state:?}");
            assert_eq!(
                state.error.as_deref(),
                Some("session timed out after 1s"),
                "state={state:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&marker).ok().as_deref(),
            Some("done\n"),
            "timeout={timeout} state={state:?}"
        );
        assert_gone(&[pid]).await;
        guard.disarm();
    }
}
