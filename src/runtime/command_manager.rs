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
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{oneshot, Notify};
use tokio::task::{AbortHandle, JoinHandle};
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
    watchers: HashMap<HandleId, JoinHandle<()>>,
    owner: Option<RunOwner>,
}

fn abort_readers(handles: &Mutex<Vec<AbortHandle>>) {
    for handle in handles.lock().unwrap().drain(..) {
        handle.abort();
    }
}

/// Upper bound on how long a killed process's readers may take to drain output
/// the process wrote before the kill (issue #659).
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Wait for the output readers to reach EOF, so bytes the child wrote before
/// the kill still land in the buffers, but never longer than
/// `READER_DRAIN_TIMEOUT`: a grandchild holding a pipe open must not stall the
/// watcher. The caller aborts whatever is left.
async fn drain_readers(readers: &Mutex<Vec<JoinHandle<()>>>) {
    let pending: Vec<JoinHandle<()>> = readers.lock().unwrap().drain(..).collect();
    let drained = async {
        for reader in pending {
            let _ = reader.await;
        }
    };
    let _ = tokio::time::timeout(READER_DRAIN_TIMEOUT, drained).await;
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
            watchers: HashMap::new(),
            owner: None,
        }
    }

    pub fn set_owner(&mut self, owner: RunOwner) {
        self.owner = Some(owner);
    }

    pub fn with_owner(mut self, owner: RunOwner) -> Self {
        self.set_owner(owner);
        self
    }

    pub fn take_watchers(&mut self) -> Vec<JoinHandle<()>> {
        self.watchers
            .drain()
            .map(|(_handle, watcher)| watcher)
            .collect()
    }

    fn spawn_task<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        if let Some(ref owner) = self.owner {
            owner.spawn_cleanup(fut)
        } else {
            Some(tokio::spawn(fut))
        }
    }

    fn spawn_abortable_task(
        &self,
        fut: impl Future<Output = ()> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        match self.owner {
            Some(ref owner) => owner.try_spawn(fut),
            None => Some(tokio::spawn(fut)),
        }
    }

    /// Spawn a background process. Returns a UUID handle immediately.
    ///
    /// The command must have stdout/stderr set to `Stdio::piped()` before calling.
    /// The owner is checked before the process starts, so a stopped run never
    /// launches it. Reader tasks buffer output lines; a watcher task collects
    /// exit status.
    pub fn spawn_background(
        &mut self,
        mut command: Command,
        cmd_display: String,
        timeout: Option<Duration>,
        tracer: Option<Tracer>,
    ) -> Result<HandleId, String> {
        if self.owner.as_ref().is_some_and(|owner| owner.is_stopped()) {
            return Err("run stopped".to_string());
        }

        let mut child = command
            .spawn()
            .map_err(|e| format!("background command failed to spawn: {}", e))?;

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
        // The watcher awaits these after a kill, so output written before the
        // kill still gets delivered (issue #659).
        let reader_joins: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        // Spawn stdout reader task (ordinary abortable task)
        let state_for_stdout = Arc::clone(&state);
        if let Some(reader) = self.spawn_abortable_task(async move {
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
            reader_aborts.lock().unwrap().push(reader.abort_handle());
            reader_joins.lock().unwrap().push(reader);
        }

        // Spawn stderr reader task (ordinary abortable task)
        let state_for_stderr = Arc::clone(&state);
        if let Some(reader) = self.spawn_abortable_task(async move {
            let reader = BufReader::new(child_stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                state_for_stderr.lock().unwrap().stderr_buf.push(line);
            }
        }) {
            reader_aborts.lock().unwrap().push(reader.abort_handle());
            reader_joins.lock().unwrap().push(reader);
        }

        // Spawn watcher task — handles: natural exit, cancel, and timeout
        let state_for_wait = Arc::clone(&state);
        let timeout_dur = timeout;
        let handle_for_trace = handle_id.clone();
        let reader_aborts_for_wait = Arc::clone(&reader_aborts);
        let reader_joins_for_wait = Arc::clone(&reader_joins);
        if let Some(watcher) = self.spawn_task(async move {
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
                    let _ = child.kill().await;
                    drain_readers(&reader_joins_for_wait).await;
                    abort_readers(&reader_aborts_for_wait);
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
                    let _ = child.kill().await;
                    drain_readers(&reader_joins_for_wait).await;
                    abort_readers(&reader_aborts_for_wait);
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
        }) {
            self.watchers.insert(handle_id.clone(), watcher);
        }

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
        {
            let s = state.lock().unwrap();
            if s.status != ProcessStatus::Running {
                return Ok(());
            }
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
    Stopped,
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
    if owner.is_some_and(RunOwner::is_stopped) {
        return Err(ForegroundError::Stopped);
    }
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
        command.kill_on_drop(true);
        command.arg("-c").arg(cmd);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let handle = mgr
            .spawn_background(command, cmd.to_string(), None, None)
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
        cmd.kill_on_drop(true);
        cmd.arg("-c")
            .arg(r#"echo $$ > "$1"; exec sleep 600"#)
            .arg("sh")
            .arg(fifo);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd
    }

    #[cfg(unix)]
    fn grandchild_fifo_command(fifo: &std::path::Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.kill_on_drop(true);
        cmd.arg("-c")
            .arg(r#"sleep 600 </dev/null & echo $!; echo "$$ $!" > "$1"; exec sleep 600"#)
            .arg("sh")
            .arg(fifo);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd
    }

    #[cfg(unix)]
    async fn read_fifo_pids(fifo: &std::path::Path) -> Vec<i32> {
        let path = fifo.to_path_buf();
        tokio::task::spawn_blocking(move || {
            std::fs::read_to_string(&path)
                .expect("read pid fifo")
                .split_whitespace()
                .map(|s| s.parse::<i32>().unwrap())
                .collect()
        })
        .await
        .expect("pid fifo reader")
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
    struct KillPid(i32);

    #[cfg(unix)]
    impl Drop for KillPid {
        fn drop(&mut self) {
            let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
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
    async fn yield_until(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..128 {
            if done() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        done()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_manager_kills_child_before_owner_stop_returns() {
        use tokio::sync::RwLock;

        use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pid.fifo");
        mkfifo(&fifo);
        let command = pid_fifo_command(&fifo);
        let _handle = mgr
            .spawn_background(command, "sh -c 'exec sleep 600'".to_string(), None, None)
            .unwrap();
        let pid = read_fifo_pids(&fifo).await[0];
        assert_eq!(owner.running(), 3);

        drop(mgr);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(5)).await;
        assert_eq!(outstanding, 0);
        assert_process_gone(pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_background_refuses_after_owner_stopped() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        owner.seal();
        let mut mgr = CommandManager::new().with_owner(owner.clone());

        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command.arg("-c").arg("exec sleep 600");
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let err = mgr
            .spawn_background(command, "stopped".to_string(), None, None)
            .unwrap_err();
        assert_eq!(err, "run stopped");
        assert!(mgr.processes.is_empty());
        assert!(mgr.kill_senders.is_empty());
        assert!(mgr.watchers.is_empty());
        assert_eq!(owner.running(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_background_refuses_before_process_starts() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        owner.seal();
        let mut mgr = CommandManager::new().with_owner(owner);
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"touch "$1""#)
            .arg("sh")
            .arg(&marker);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let err = mgr
            .spawn_background(command, "touch marker".to_string(), None, None)
            .unwrap_err();
        assert_eq!(err, "run stopped");
        assert!(
            !marker.exists(),
            "a refused background command still started its process"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_foreground_refuses_after_owner_stopped() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        owner.seal();
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.kill_on_drop(true);
        cmd.arg("-c").arg(r#"touch "$1""#).arg("sh").arg(&marker);

        let err = run_foreground(cmd, None, Some(&owner)).await.unwrap_err();
        assert!(matches!(err, ForegroundError::Stopped));
        assert!(!marker.exists(), "stopped owner still spawned the command");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_command_keeps_last_output() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("wrote.fifo");
        mkfifo(&fifo);
        let mut mgr = CommandManager::new();

        let pid_path = tmp.path().join("pid");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"echo $$ > "$2"; echo ready; echo > "$1"; exec sleep 600"#)
            .arg("sh")
            .arg(&fifo)
            .arg(&pid_path);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let handle = mgr
            .spawn_background(command, "echo ready; sleep".to_string(), None, None)
            .unwrap();

        // Block the only runtime thread until the shell has written "ready" to
        // the pipe, so the reader tasks cannot consume it before cancel.
        let _ = std::fs::read_to_string(&fifo).unwrap();
        let direct_pid = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        mgr.cancel(&handle).unwrap();
        let watchers = mgr.take_watchers();
        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }

        let output = mgr.output(&handle).unwrap();
        let stdout = match &record_fields(&output)["stdout"].value {
            Value::Text(stdout) => stdout.clone(),
            other => panic!("expected stdout text, got {other:?}"),
        };
        assert!(
            stdout.contains("ready"),
            "cancelled command lost its last output: {stdout:?}"
        );
        assert_process_gone(direct_pid);
        drop(mgr);
    }

    /// How long after the status turns `Cancelled`/`TimedOut` the test releases
    /// the grandchild's newline. The status is set before the kill and the
    /// pre-fix watcher aborts the readers microseconds later, so this delay
    /// decides which code path delivers `ready`; with the drain it leaves 180 ms
    /// of `READER_DRAIN_TIMEOUT` unused.
    #[cfg(unix)]
    const LATE_NEWLINE_DELAY: Duration = Duration::from_millis(20);

    /// Bound for every wait these tests perform, so a process side that never
    /// writes its output, never reaches the expected status, or never opens the
    /// FIFO fails the test instead of hanging it.
    #[cfg(unix)]
    const TEST_WAIT_LIMIT: Duration = Duration::from_secs(5);

    /// Spawn `first\nready` in a single write, so the reader takes both out of
    /// the pipe in one read: `first` is delivered as a line, `ready` stays in
    /// the reader waiting for its newline. The grandchild holds the pipe open
    /// (no EOF) and writes that newline only once a line arrives on `go`, so
    /// the test decides when `ready` becomes deliverable.
    ///
    /// `cat` is the write: the shell's own `printf` flushes `first\n` first and
    /// `ready` only later, so a kill between those two writes loses `ready`
    /// before it ever reaches the pipe (observed under load). `cat` moves what
    /// it read in one `write(2)`, which is what lets the test treat `first`
    /// reaching the buffer as proof that the reader also has `ready`.
    #[cfg(unix)]
    fn spawn_partial_line(
        mgr: &mut CommandManager,
        go: &std::path::Path,
        timeout: Option<Duration>,
    ) -> (HandleId, Arc<Mutex<ProcessState>>) {
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"{ read _ < "$1"; echo; } & printf 'first\nready' | cat; exec sleep 600"#)
            .arg("sh")
            .arg(go);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let handle = mgr
            .spawn_background(command, "first/ready; sleep".to_string(), timeout, None)
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        (handle, state)
    }

    /// `first` in the buffer is the rendezvous: it proves the process wrote its
    /// output and that the reader pulled both parts out of the pipe. Bounded, so
    /// a process that never gets there fails the test instead of hanging it.
    #[cfg(unix)]
    async fn first_stdout_line_bounded(state: &Arc<Mutex<ProcessState>>) -> String {
        match tokio::time::timeout(TEST_WAIT_LIMIT, first_stdout_line(state)).await {
            Ok(line) => line,
            Err(_) => panic!("process delivered no output within {TEST_WAIT_LIMIT:?}"),
        }
    }

    /// Poll the process state until the watcher marks it `status`, wait
    /// `LATE_NEWLINE_DELAY`, then release the grandchild's newline. Keying on
    /// the status makes the ordering explicit: the newline lands a fixed delay
    /// after the kill took effect, not after a time measured from process start.
    #[cfg(unix)]
    fn release_newline_when(
        state: Arc<Mutex<ProcessState>>,
        status: ProcessStatus,
        go: std::path::PathBuf,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let deadline = Instant::now() + TEST_WAIT_LIMIT;
            while state.lock().unwrap().status != status {
                assert!(
                    Instant::now() < deadline,
                    "process status never reached {status:?}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(LATE_NEWLINE_DELAY);
            write_fifo_line(&go);
        })
    }

    /// Open the FIFO write end without blocking (`O_NONBLOCK`, retried while no
    /// reader has it open) and write one line, giving up after `TEST_WAIT_LIMIT`
    /// with a clear message.
    #[cfg(unix)]
    fn write_fifo_line(path: &std::path::Path) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let deadline = Instant::now() + TEST_WAIT_LIMIT;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                Ok(mut file) => {
                    file.write_all(b"go\n").expect("write FIFO line");
                    return;
                }
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        Instant::now() < deadline,
                        "no reader opened {} within {TEST_WAIT_LIMIT:?}",
                        path.display()
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("cannot open {} for writing: {e}", path.display()),
            }
        }
    }

    /// Take the output text out of an `output()` record.
    #[cfg(unix)]
    fn output_stdout(mgr: &CommandManager, handle: &str) -> String {
        let output = mgr.output(handle).unwrap();
        match &record_fields(&output)["stdout"].value {
            Value::Text(stdout) => stdout.clone(),
            other => panic!("expected stdout text, got {other:?}"),
        }
    }

    /// A cancel must let the readers finish output the process wrote before the
    /// kill (issue #659). Here the reader holds `ready` without its newline and
    /// the pipe carries neither bytes nor EOF, so nothing can wake it until the
    /// test releases the grandchild's newline 20 ms after the status turns
    /// `Cancelled`. Without the fix the watcher aborts the reader microseconds
    /// into those 20 ms and stdout keeps only `first`; with it the watcher
    /// drains first.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn cancel_keeps_output_the_reader_has_not_delivered_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let mut mgr = CommandManager::new();
        let (handle, state) = spawn_partial_line(&mut mgr, &go, None);

        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let release = release_newline_when(Arc::clone(&state), ProcessStatus::Cancelled, go);
        mgr.cancel(&handle).unwrap();
        let watchers = mgr.take_watchers();
        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        release.join().expect("newline thread");

        assert_eq!(state.lock().unwrap().status, ProcessStatus::Cancelled);
        let stdout = output_stdout(&mgr, &handle);
        assert!(
            stdout.contains("first") && stdout.contains("ready"),
            "cancel lost output written before the kill: {stdout:?}"
        );
        drop(mgr);
    }

    /// The timeout arm owes the readers the same drain as the cancel arm
    /// (issue #659). The 300 ms timeout fires long after the process wrote its
    /// output, and the newline follows 20 ms after the status turns `TimedOut`:
    /// by then the pre-fix watcher has already aborted the readers, while the
    /// drain still has 180 ms to run. Without the fix `ready` is lost.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn timeout_keeps_output_the_reader_has_not_delivered_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let mut mgr = CommandManager::new();
        let (handle, state) = spawn_partial_line(&mut mgr, &go, Some(Duration::from_millis(300)));

        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let release = release_newline_when(Arc::clone(&state), ProcessStatus::TimedOut, go);
        let watchers = mgr.take_watchers();
        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        release.join().expect("newline thread");

        assert_eq!(state.lock().unwrap().status, ProcessStatus::TimedOut);
        let stdout = output_stdout(&mgr, &handle);
        assert!(
            stdout.contains("first") && stdout.contains("ready"),
            "timed out command lost output written before the kill: {stdout:?}"
        );
        drop(mgr);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_all_then_awaiting_taken_watchers_reaps_child() {
        let mut mgr = CommandManager::new();
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pid.fifo");
        mkfifo(&fifo);
        let command = pid_fifo_command(&fifo);
        let _handle = mgr
            .spawn_background(command, "sleep".to_string(), None, None)
            .unwrap();
        let pid = read_fifo_pids(&fifo).await[0];

        mgr.shutdown_all();
        let watchers = mgr.take_watchers();
        assert_eq!(watchers.len(), 1);
        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        assert_process_gone(pid);
        drop(mgr);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_owner_does_not_adopt_existing_tasks() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new();
        let tmp = tempfile::tempdir().unwrap();
        let before_fifo = tmp.path().join("before.fifo");
        mkfifo(&before_fifo);
        let command = pid_fifo_command(&before_fifo);
        let before_handle = mgr
            .spawn_background(command, "before owner".to_string(), None, None)
            .unwrap();
        let before_pid = read_fifo_pids(&before_fifo).await[0];
        assert_eq!(owner.running(), 0);

        mgr.set_owner(owner.clone());
        assert_eq!(owner.running(), 0);

        let after_fifo = tmp.path().join("after.fifo");
        mkfifo(&after_fifo);
        let command = pid_fifo_command(&after_fifo);
        let after_handle = mgr
            .spawn_background(command, "after owner".to_string(), None, None)
            .unwrap();
        let after_pid = read_fifo_pids(&after_fifo).await[0];
        assert_eq!(owner.running(), 3);

        mgr.cancel(&before_handle).unwrap();
        mgr.cancel(&after_handle).unwrap();
        let watchers = mgr.take_watchers();
        assert_eq!(watchers.len(), 2);
        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        assert!(
            yield_until(|| owner.running() == 0).await,
            "owner still has {} task(s)",
            owner.running()
        );
        assert_process_gone(before_pid);
        assert_process_gone(after_pid);
        drop(mgr);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_foreground_captures_output_and_status() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.kill_on_drop(true);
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
        assert_eq!(owner.running(), 0);
        assert_process_gone(pid);
    }

    // Dropping the future kills and reaps the direct child, and the owner has
    // no outstanding tasks after stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_run_foreground_future_kills_and_reaps_direct_child() {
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
        assert_eq!(owner.running(), 0);
        assert_process_gone(pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_manager_ends_readers_with_grandchild_pipes() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pids.fifo");
        mkfifo(&fifo);
        let command = grandchild_fifo_command(&fifo);
        let handle = mgr
            .spawn_background(
                command,
                "background with grandchild".to_string(),
                None,
                None,
            )
            .unwrap();
        let direct_pid = read_fifo_pids(&fifo).await[0];

        let state = Arc::clone(&mgr.processes[&handle]);
        let leftover_pid = first_stdout_line(&state)
            .await
            .trim()
            .parse::<i32>()
            .unwrap();
        let _leftover = KillPid(leftover_pid);
        let watchers = mgr.take_watchers();
        assert_eq!(watchers.len(), 1);
        drop(mgr);

        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        assert!(!owner.is_stopped());
        assert!(
            yield_until(|| owner.running() == 0).await,
            "owner still has {} task(s)",
            owner.running()
        );
        assert_process_gone(direct_pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_unowned_manager_ends_readers_with_grandchild_pipes() {
        let mut mgr = CommandManager::new();
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pids.fifo");
        mkfifo(&fifo);
        let command = grandchild_fifo_command(&fifo);
        let handle = mgr
            .spawn_background(
                command,
                "background with grandchild".to_string(),
                None,
                None,
            )
            .unwrap();
        let direct_pid = read_fifo_pids(&fifo).await[0];

        let state = Arc::clone(&mgr.processes[&handle]);
        let leftover_pid = first_stdout_line(&state)
            .await
            .trim()
            .parse::<i32>()
            .unwrap();
        let _leftover = KillPid(leftover_pid);
        let reader_handles: Vec<AbortHandle> = mgr.reader_aborts[&handle].lock().unwrap().clone();
        assert_eq!(reader_handles.len(), 2);
        let watchers = mgr.take_watchers();
        assert_eq!(watchers.len(), 1);
        drop(mgr);

        for watcher in watchers {
            watcher.await.expect("watcher should finish cleanly");
        }
        assert!(
            yield_until(|| reader_handles.iter().all(|handle| handle.is_finished())).await,
            "reader tasks did not end after manager drop"
        );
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
        let _leftover = KillPid(leftover_pid);
        drop(run);

        let registry: SharedInstanceRegistry = Arc::new(RwLock::new(InstanceRegistry::new()));
        let stop_result = tokio::time::timeout(
            Duration::from_secs(10),
            owner.stop(&registry, None, Duration::from_secs(5)),
        )
        .await;
        let outstanding = stop_result.expect("owner.stop exceeded test timeout");
        assert_eq!(outstanding, 0);
        assert_eq!(owner.running(), 0);
        assert_process_gone(direct_pid);
    }
}
