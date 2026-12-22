// FORGE command manager — background process lifecycle (issue #162)
//
// Manages background command processes with UUID-based handles.
// Processes are spawned with piped stdout/stderr; reader tasks accumulate
// output lines into shared buffers that agents can poll via command.output().

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout};
use tokio::sync::{oneshot, Notify};
use tokio::task::AbortHandle;
use uuid::Uuid;

use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::task_owner::RunOwner;
use crate::tracer::Tracer;

// ── Types ────────────────────────────────────────────────────────────────────

pub type HandleId = String;
pub type SharedCommandManager = Arc<Mutex<CommandManager>>;

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessStatus {
    Running,
    Completed { exit_code: i32, success: bool },
    Cancelled,
    TimedOut,
}

impl ProcessStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProcessStatus::Running => "running",
            ProcessStatus::Completed { .. } => "completed",
            ProcessStatus::Cancelled => "cancelled",
            ProcessStatus::TimedOut => "timed_out",
        }
    }

    /// Confidence rule for a background process (Principle I — Honesty):
    /// success → 0.9, failure/cancelled/timed-out → 0.3, still running → 0.5.
    /// The 0.9 / 0.3 mapping matches foreground `command`.
    fn confidence(&self) -> f32 {
        match self {
            ProcessStatus::Completed { success: true, .. } => 0.9,
            ProcessStatus::Running => 0.5,
            _ => 0.3,
        }
    }
}

/// Shared interior state between the manager and background reader tasks.
pub struct ProcessState {
    pub id: HandleId,
    pub status: ProcessStatus,
    pub stdout_buf: Vec<String>,
    pub stderr_buf: Vec<String>,
    pub cmd_display: String,
    pub started_at: Instant,
    pub stdout_notify: Arc<Notify>,
}

// ── CommandManager ───────────────────────────────────────────────────────────

pub struct CommandManager {
    processes: HashMap<HandleId, Arc<Mutex<ProcessState>>>,
    /// Senders to request kill from the watcher task.
    kill_senders: HashMap<HandleId, oneshot::Sender<()>>,
    reader_aborts: HashMap<HandleId, Arc<Mutex<Vec<AbortHandle>>>>,
    owner: Option<RunOwner>,
}

fn abort_readers(handles: &Mutex<Vec<AbortHandle>>) {
    for handle in handles.lock().unwrap().drain(..) {
        handle.abort();
    }
}

impl Default for CommandManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandManager {
    pub fn new() -> Self {
        Self {
            processes: HashMap::new(),
            kill_senders: HashMap::new(),
            reader_aborts: HashMap::new(),
            owner: None,
        }
    }

    pub fn with_owner(mut self, owner: RunOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    fn spawn_task<T: Send + 'static>(&self, fut: impl Future<Output = T> + Send + 'static) {
        if let Some(ref owner) = self.owner {
            let _ = owner.spawn_cleanup(fut);
        } else {
            tokio::spawn(fut);
        }
    }

    fn spawn_abortable_task(
        &self,
        fut: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        match self.owner {
            Some(ref owner) => owner.try_spawn(fut).map(|handle| handle.abort_handle()),
            None => Some(tokio::spawn(fut).abort_handle()),
        }
    }

    /// Spawn a background process. Returns a UUID handle immediately.
    ///
    /// The child must have stdout/stderr set to `Stdio::piped()` before calling.
    /// Reader tasks buffer output lines; a watcher task collects exit status.
    pub fn spawn_background(
        &mut self,
        mut child: Child,
        cmd_display: String,
        timeout: Option<Duration>,
        tracer: Option<Tracer>,
    ) -> Result<HandleId, String> {
        let handle_id = Uuid::new_v4().to_string();

        // Take piped streams from the child
        let child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| "child stdout not piped".to_string())?;
        let child_stderr = child
            .stderr
            .take()
            .ok_or_else(|| "child stderr not piped".to_string())?;

        let state = Arc::new(Mutex::new(ProcessState {
            id: handle_id.clone(),
            status: ProcessStatus::Running,
            stdout_buf: Vec::new(),
            stderr_buf: Vec::new(),
            cmd_display: cmd_display.clone(),
            started_at: Instant::now(),
            stdout_notify: Arc::new(Notify::new()),
        }));

        // Kill channel: cancel sends (), watcher receives and kills child
        let (kill_tx, kill_rx) = oneshot::channel::<()>();

        self.processes.insert(handle_id.clone(), Arc::clone(&state));
        self.kill_senders.insert(handle_id.clone(), kill_tx);
        let reader_aborts = Arc::new(Mutex::new(Vec::new()));
        self.reader_aborts
            .insert(handle_id.clone(), Arc::clone(&reader_aborts));

        // Spawn stdout reader task (ordinary abortable task)
        let state_for_stdout = Arc::clone(&state);
        if let Some(abort) = self.spawn_abortable_task(async move {
            let reader = BufReader::new(child_stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let notify = {
                    let mut s = state_for_stdout.lock().unwrap();
                    s.stdout_buf.push(line);
                    Arc::clone(&s.stdout_notify)
                };
                notify.notify_one();
            }
        }) {
            reader_aborts.lock().unwrap().push(abort);
        }

        // Spawn stderr reader task (ordinary abortable task)
        let state_for_stderr = Arc::clone(&state);
        if let Some(abort) = self.spawn_abortable_task(async move {
            let reader = BufReader::new(child_stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                state_for_stderr.lock().unwrap().stderr_buf.push(line);
            }
        }) {
            reader_aborts.lock().unwrap().push(abort);
        }

        // Spawn watcher task — handles: natural exit, cancel, and timeout
        let state_for_wait = Arc::clone(&state);
        let timeout_dur = timeout;
        let handle_for_trace = handle_id.clone();
        let reader_aborts_for_wait = Arc::clone(&reader_aborts);
        self.spawn_task(async move {
            let start = std::time::Instant::now();

            // Create a future that sleeps for the timeout duration, or never
            // completes if no timeout is set.
            let timeout_fut = async {
                match timeout_dur {
                    Some(dur) => tokio::time::sleep(dur).await,
                    None => std::future::pending::<()>().await,
                }
            };

            let success = tokio::select! {
                exit = child.wait() => {
                    let mut s = state_for_wait.lock().unwrap();
                    if s.status == ProcessStatus::Running {
                        match exit {
                            Ok(status) => {
                                let ok = status.success();
                                s.status = ProcessStatus::Completed {
                                    exit_code: status.code().unwrap_or(-1),
                                    success: ok,
                                };
                                ok
                            }
                            Err(_) => {
                                s.status = ProcessStatus::Completed {
                                    exit_code: -1,
                                    success: false,
                                };
                                false
                            }
                        }
                    } else {
                        false
                    }
                }
                _ = kill_rx => {
                    // Cancel requested
                    {
                        let mut s = state_for_wait.lock().unwrap();
                        if s.status != ProcessStatus::Running {
                            return;
                        }
                        s.status = ProcessStatus::Cancelled;
                    }
                    abort_readers(&reader_aborts_for_wait);
                    let _ = child.kill().await;
                    false
                }
                _ = timeout_fut => {
                    // Timeout expired
                    {
                        let mut s = state_for_wait.lock().unwrap();
                        if s.status != ProcessStatus::Running {
                            return;
                        }
                        s.status = ProcessStatus::TimedOut;
                    }
                    abort_readers(&reader_aborts_for_wait);
                    let _ = child.kill().await;
                    false
                }
            };

            // Trace completion (Principle VIII — Accountability)
            if let Some(ref t) = tracer {
                t.command_bg_complete(
                    &handle_for_trace,
                    success,
                    start.elapsed().as_millis() as u64,
                );
            }
        });

        Ok(handle_id)
    }

    /// Get the status of a background process as a FORGE Record.
    pub fn status(&self, handle: &str) -> Result<ConfidentValue, String> {
        let state = self
            .processes
            .get(handle)
            .ok_or_else(|| format!("unknown command handle: {}", handle))?;
        let s = state.lock().unwrap();

        // Principle I (Honesty) — the record and every field carry the same
        // confidence as the process state.
        let confidence = s.status.confidence();

        let mut fields = HashMap::new();
        fields.insert(
            "status".to_string(),
            ConfidentValue::from_exec(Value::Text(s.status.as_str().to_string()), confidence),
        );

        match &s.status {
            ProcessStatus::Completed { exit_code, success } => {
                fields.insert(
                    "exit_code".to_string(),
                    ConfidentValue::from_exec(Value::Number(*exit_code as f64), confidence),
                );
                fields.insert(
                    "success".to_string(),
                    ConfidentValue::from_exec(Value::Bool(*success), confidence),
                );
            }
            _ => {
                fields.insert(
                    "exit_code".to_string(),
                    ConfidentValue::from_exec(Value::Unit, confidence),
                );
                fields.insert(
                    "success".to_string(),
                    ConfidentValue::from_exec(Value::Unit, confidence),
                );
            }
        }

        Ok(ConfidentValue::from_exec(Value::Record(fields), confidence))
    }

    /// Get buffered output from a background process as a FORGE Record.
    pub fn output(&self, handle: &str) -> Result<ConfidentValue, String> {
        let state = self
            .processes
            .get(handle)
            .ok_or_else(|| format!("unknown command handle: {}", handle))?;
        let s = state.lock().unwrap();

        let complete = s.status != ProcessStatus::Running;
        // Principle I (Honesty) — same mapping as status(), at record and
        // field level.
        let confidence = s.status.confidence();

        let mut fields = HashMap::new();
        fields.insert(
            "stdout".to_string(),
            ConfidentValue::from_exec(Value::Text(s.stdout_buf.join("\n")), confidence),
        );
        fields.insert(
            "stderr".to_string(),
            ConfidentValue::from_exec(Value::Text(s.stderr_buf.join("\n")), confidence),
        );
        fields.insert(
            "complete".to_string(),
            ConfidentValue::from_exec(Value::Bool(complete), confidence),
        );

        Ok(ConfidentValue::from_exec(Value::Record(fields), confidence))
    }

    /// Cancel a background process. Sends kill signal via the oneshot channel.
    pub fn cancel(&mut self, handle: &str) -> Result<(), String> {
        let state = self
            .processes
            .get(handle)
            .ok_or_else(|| format!("unknown command handle: {}", handle))?;
        let running = {
            let s = state.lock().unwrap();
            s.status == ProcessStatus::Running
        };
        if let Some(aborts) = self.reader_aborts.remove(handle) {
            abort_readers(&aborts);
        }
        if !running {
            return Ok(());
        }

        if let Some(tx) = self.kill_senders.remove(handle) {
            let _ = tx.send(());
        }

        Ok(())
    }

    /// Shut down all running background processes.
    pub fn shutdown_all(&mut self) {
        let running_handles: Vec<HandleId> = self
            .processes
            .iter()
            .filter(|(_, s)| {
                let state = s.lock().unwrap();
                state.status == ProcessStatus::Running
            })
            .map(|(id, _)| id.clone())
            .collect();

        for handle in running_handles {
            if let Some(tx) = self.kill_senders.remove(&handle) {
                let _ = tx.send(());
            }
        }
        for (_handle, aborts) in self.reader_aborts.drain() {
            abort_readers(&aborts);
        }
    }
}

impl Drop for CommandManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

// ── Foreground commands ──────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ForegroundError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
    Timeout,
}

struct ChildGuard {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    owner: Option<RunOwner>,
}

impl ChildGuard {
    fn disarm(&mut self) {
        self.child = None;
        self.stdout = None;
        self.stderr = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Drop pipe read handles first: a descendant holding the write ends
        // must not keep cleanup waiting for end-of-file.
        self.stdout = None;
        self.stderr = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.start_kill();
        if let Some(owner) = self.owner.take() {
            let _ = owner.spawn_cleanup(async move {
                let _ = child.wait().await;
            });
        }
    }
}

/// Run a foreground command and capture its output. On timeout or cancellation
/// the direct child is killed and, with an owner, its exit is awaited there.
// ponytail: direct child only; a shell's own children can outlive it. Process-group kill needs a SIGINT handler in forge run first.
pub async fn run_foreground(
    mut cmd: tokio::process::Command,
    timeout: Option<Duration>,
    owner: Option<&RunOwner>,
) -> Result<std::process::Output, ForegroundError> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(ForegroundError::Spawn)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let mut guard = ChildGuard {
        child: Some(child),
        stdout: Some(stdout),
        stderr: Some(stderr),
        owner: owner.cloned(),
    };

    let wait = async {
        let child = guard.child.as_mut().expect("child present");
        let stdout = guard.stdout.as_mut().expect("piped stdout");
        let stderr = guard.stderr.as_mut().expect("piped stderr");
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let (status, stdout_res, stderr_res) = tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_buf),
            stderr.read_to_end(&mut stderr_buf),
        );
        let status = status.map_err(ForegroundError::Wait)?;
        stdout_res.map_err(ForegroundError::Wait)?;
        stderr_res.map_err(ForegroundError::Wait)?;
        Ok(std::process::Output {
            status,
            stdout: stdout_buf,
            stderr: stderr_buf,
        })
    };

    let result = match timeout {
        Some(dur) => tokio::time::timeout(dur, wait)
            .await
            .map_err(|_| ForegroundError::Timeout)?,
        None => wait.await,
    };
    if result.is_ok() {
        guard.disarm();
    }
    result
}

// ── Tests (issue #507 — confidence follows exit status) ──────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn record_fields(cv: &ConfidentValue) -> &HashMap<String, ConfidentValue> {
        match &cv.value {
            Value::Record(fields) => fields,
            other => panic!("expected a Record, got {:?}", other),
        }
    }

    /// The record and every one of its fields carry the same confidence.
    fn assert_confidence(cv: &ConfidentValue, expected: f32, label: &str) {
        assert_eq!(cv.confidence, expected, "{} record", label);
        let fields = record_fields(cv);
        assert!(!fields.is_empty(), "{} record has no fields", label);
        for (name, field) in fields {
            assert_eq!(field.confidence, expected, "{} field {}", label, name);
        }
    }

    /// A manager holding one process in `state`, without spawning anything.
    fn manager_in(state: ProcessStatus) -> CommandManager {
        let mut mgr = CommandManager::new();
        mgr.processes.insert(
            "h".to_string(),
            Arc::new(Mutex::new(ProcessState {
                id: "h".to_string(),
                status: state,
                stdout_buf: Vec::new(),
                stderr_buf: Vec::new(),
                cmd_display: "test".to_string(),
                started_at: Instant::now(),
                stdout_notify: Arc::new(Notify::new()),
            })),
        );
        mgr
    }

    /// Spawn a real process through the manager and wait until it exits.
    #[cfg(not(target_os = "windows"))]
    async fn spawn_and_wait(cmd: &str) -> (CommandManager, HandleId) {
        let mut mgr = CommandManager::new();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(cmd);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let child = command.spawn().unwrap();
        let handle = mgr
            .spawn_background(child, cmd.to_string(), None, None)
            .unwrap();

        for _ in 0..500 {
            let done = mgr.processes[&handle].lock().unwrap().status != ProcessStatus::Running;
            if done {
                return (mgr, handle);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("background process did not finish: {}", cmd);
    }

    /// Every lifecycle state, in both views (issue #507 review).
    #[test]
    fn every_state_carries_its_confidence_in_both_views() {
        let states = [
            (
                ProcessStatus::Completed {
                    exit_code: 0,
                    success: true,
                },
                0.9,
            ),
            (
                ProcessStatus::Completed {
                    exit_code: 3,
                    success: false,
                },
                0.3,
            ),
            (ProcessStatus::Cancelled, 0.3),
            (ProcessStatus::TimedOut, 0.3),
            (ProcessStatus::Running, 0.5),
        ];

        for (state, expected) in states {
            let mgr = manager_in(state.clone());
            assert_confidence(
                &mgr.status("h").unwrap(),
                expected,
                &format!("status {:?}", state),
            );
            assert_confidence(
                &mgr.output("h").unwrap(),
                expected,
                &format!("output {:?}", state),
            );
        }
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn failed_process_reports_low_confidence() {
        let (mgr, handle) = spawn_and_wait("exit 3").await;

        let status = mgr.status(&handle).unwrap();
        assert_confidence(&status, 0.3, "failed status");
        assert!(matches!(
            record_fields(&status)["success"].value,
            Value::Bool(false)
        ));
        assert!(matches!(
            record_fields(&status)["exit_code"].value,
            Value::Number(n) if n == 3.0
        ));

        let output = mgr.output(&handle).unwrap();
        assert_confidence(&output, 0.3, "failed output");
        assert!(matches!(
            record_fields(&output)["complete"].value,
            Value::Bool(true)
        ));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn successful_process_reports_high_confidence() {
        let (mgr, handle) = spawn_and_wait("exit 0").await;

        let status = mgr.status(&handle).unwrap();
        assert_confidence(&status, 0.9, "successful status");
        assert!(matches!(
            record_fields(&status)["success"].value,
            Value::Bool(true)
        ));

        let output = mgr.output(&handle).unwrap();
        assert_confidence(&output, 0.9, "successful output");
        assert!(matches!(
            record_fields(&output)["complete"].value,
            Value::Bool(true)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_manager_kills_child_before_owner_stop_returns() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());

        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("exec sleep 600");
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let child = command.spawn().unwrap();
        let pid = child.id().expect("child pid") as i32;
        let _handle = mgr
            .spawn_background(child, "sh -c 'exec sleep 600'".to_string(), None, None)
            .unwrap();
        assert_eq!(owner.running(), 3);

        drop(mgr);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(5)).await;
        assert_eq!(outstanding, 0);
        let result = unsafe { libc::kill(pid, 0) };
        assert_eq!(result, -1, "child process {pid} still exists");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    fn mkfifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    fn pid_fifo_command(fifo: &std::path::Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(r#"echo $$ > "$1"; exec sleep 600"#)
            .arg("sh")
            .arg(fifo);
        cmd
    }

    #[cfg(unix)]
    fn assert_process_gone(pid: i32) {
        let result = unsafe { libc::kill(pid, 0) };
        assert_eq!(result, -1, "child process {pid} still exists");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_foreground_captures_output_and_status() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("printf out; printf err >&2; exit 3");
        let output = run_foreground(cmd, None, None).await.unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "out");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "err");
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn run_foreground_timeout_kills_child() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pid.fifo");
        mkfifo(&fifo);
        let cmd = pid_fifo_command(&fifo);
        let owner = RunOwner::new();
        let mut run = Box::pin(run_foreground(
            cmd,
            Some(Duration::from_secs(5)),
            Some(&owner),
        ));
        let path = fifo.clone();
        let started = tokio::task::spawn_blocking(move || {
            std::fs::read_to_string(&path)
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap()
        });
        let pid = tokio::select! {
            pid = started => pid.unwrap(),
            res = &mut run => panic!("run_foreground returned early: {res:?}"),
        };

        tokio::time::advance(Duration::from_secs(6)).await;
        let err = run.await.expect_err("expected timeout");
        assert!(matches!(err, ForegroundError::Timeout));

        tokio::time::resume();
        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(5)).await;
        assert_eq!(outstanding, 0);
        assert_process_gone(pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_run_foreground_future_kills_child() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pid.fifo");
        mkfifo(&fifo);
        let cmd = pid_fifo_command(&fifo);
        let owner = RunOwner::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let path = fifo.clone();
        tokio::spawn(async move {
            let pid = tokio::task::spawn_blocking(move || {
                std::fs::read_to_string(&path)
                    .unwrap()
                    .trim()
                    .parse::<i32>()
                    .unwrap()
            })
            .await
            .unwrap();
            let _ = started_tx.send(pid);
        });
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
        let mut run = Box::pin(run_foreground(cmd, None, Some(&owner)));
        let pid = tokio::select! {
            pid = started_rx => pid.unwrap(),
            res = &mut run => panic!("run_foreground returned early: {res:?}"),
        };

        drop_tx.send(()).unwrap();
        tokio::select! {
            _ = &mut run => panic!("run_foreground returned early"),
            _ = drop_rx => {}
        }
        drop(run);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(5)).await;
        assert_eq!(outstanding, 0);
        assert_process_gone(pid);
    }

    #[cfg(unix)]
    async fn first_stdout_line(state: &Arc<Mutex<ProcessState>>) -> String {
        loop {
            let notify = {
                let s = state.lock().unwrap();
                if let Some(line) = s.stdout_buf.first() {
                    return line.clone();
                }
                Arc::clone(&s.stdout_notify)
            };
            notify.notified().await;
        }
    }

    #[cfg(unix)]
    fn grandchild_fifo_command(fifo: &std::path::Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(r#"sleep 600 </dev/null & echo $!; echo "$$ $!" > "$1"; exec sleep 600"#)
            .arg("sh")
            .arg(fifo);
        cmd
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_manager_does_not_wait_for_grandchild_pipes() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());

        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 600 </dev/null & echo $!; exec sleep 600");
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let child = command.spawn().unwrap();
        let direct_pid = child.id().expect("child pid") as i32;
        let handle = mgr
            .spawn_background(child, "background with grandchild".to_string(), None, None)
            .unwrap();

        let state = Arc::clone(&mgr.processes[&handle]);
        let leftover_pid = first_stdout_line(&state)
            .await
            .trim()
            .parse::<i32>()
            .unwrap();
        drop(mgr);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let stop_result = tokio::time::timeout(
            Duration::from_secs(10),
            owner.stop(&registry, None, Duration::from_secs(5)),
        )
        .await;
        let _ = unsafe { libc::kill(leftover_pid, libc::SIGKILL) };
        let outstanding = stop_result.expect("owner.stop exceeded test timeout");
        assert_eq!(outstanding, 0);
        assert_process_gone(direct_pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_run_foreground_future_does_not_wait_for_grandchild_pipes() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pid.fifo");
        mkfifo(&fifo);
        let cmd = grandchild_fifo_command(&fifo);
        let owner = RunOwner::new();
        let mut run = Box::pin(run_foreground(cmd, None, Some(&owner)));
        let path = fifo.clone();
        let started = tokio::task::spawn_blocking(move || {
            let text = std::fs::read_to_string(&path).unwrap();
            let mut pids = text.split_whitespace().map(|s| s.parse::<i32>().unwrap());
            (pids.next().unwrap(), pids.next().unwrap())
        });
        let (direct_pid, leftover_pid) = tokio::select! {
            pids = started => pids.unwrap(),
            res = &mut run => panic!("run_foreground returned early: {res:?}"),
        };
        drop(run);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let stop_result = tokio::time::timeout(
            Duration::from_secs(10),
            owner.stop(&registry, None, Duration::from_secs(5)),
        )
        .await;
        let _ = unsafe { libc::kill(leftover_pid, libc::SIGKILL) };
        let outstanding = stop_result.expect("owner.stop exceeded test timeout");
        assert_eq!(outstanding, 0);
        assert_process_gone(direct_pid);
    }
}
