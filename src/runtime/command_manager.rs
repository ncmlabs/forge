// FORGE command manager — background process lifecycle (issue #162)
//
// Manages background command processes with UUID-based handles.
// Processes are spawned with piped stdout/stderr; reader tasks accumulate
// output lines into shared buffers that agents can poll via command.output().

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{oneshot, watch, Notify};
use tokio::task::JoinHandle;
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
    watchers: HashMap<HandleId, JoinHandle<()>>,
    owner: Option<RunOwner>,
}

/// Upper bound on how long a terminal process's readers may take to drain
/// output the process wrote (issues #659, #661).
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Wait for the output readers to reach EOF, so bytes the process wrote still
/// land in the buffers, but never longer than `READER_DRAIN_TIMEOUT`: a
/// grandchild holding a pipe open must not stall the watcher. Remaining readers
/// are stopped and awaited.
async fn drain_readers(readers: &mut Vec<JoinHandle<()>>, stop: &watch::Sender<bool>) {
    let deadline = tokio::time::Instant::now() + READER_DRAIN_TIMEOUT;
    let mut pending = Vec::new();
    while let Some(mut reader) = readers.pop() {
        if tokio::time::timeout_at(deadline, &mut reader)
            .await
            .is_err()
        {
            pending.push(reader);
            pending.append(readers);
            break;
        }
    }
    if !pending.is_empty() {
        let _ = stop.send(true);
        for reader in pending {
            let _ = reader.await;
        }
    }
}

/// Push one line, preserving the `lines()` format: a trailing `\n` and an
/// optional `\r` before it are stripped, and invalid UTF-8 stops the reader as
/// before.
fn deliver_line(buf: &mut Vec<u8>, state: &Arc<Mutex<ProcessState>>, stderr: bool) -> bool {
    if buf.is_empty() {
        return true;
    }
    let mut end = buf.len();
    if buf.ends_with(b"\n") {
        end -= 1;
        if end > 0 && buf[end - 1] == b'\r' {
            end -= 1;
        }
    }
    let Ok(line) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    let line = line.to_string();
    buf.clear();
    if stderr {
        state.lock().unwrap().stderr_buf.push(line);
    } else {
        let notify = {
            let mut s = state.lock().unwrap();
            s.stdout_buf.push(line);
            Arc::clone(&s.stdout_notify)
        };
        notify.notify_one();
    }
    true
}

/// Deliver every complete line left in `buf`, then the remainder as a partial
/// line. Stops at the first line `deliver_line` rejects.
fn deliver_buffered_lines(
    buf: &mut Vec<u8>,
    state: &Arc<Mutex<ProcessState>>,
    stderr: bool,
) -> bool {
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let mut line: Vec<u8> = buf.drain(..=pos).collect();
        if !deliver_line(&mut line, state, stderr) {
            return false;
        }
    }
    deliver_line(buf, state, stderr)
}

/// Read one stream into lines. The buffer lives across a stop signal, so a
/// trailing line without a newline is delivered when the watcher stops the
/// reader at the drain bound (issues #661, #665).
async fn read_output<R: AsyncRead + Unpin>(
    stream: R,
    state: Arc<Mutex<ProcessState>>,
    mut stop: watch::Receiver<bool>,
    stderr: bool,
) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        let result = tokio::select! {
            _ = stop.changed() => None,
            res = reader.read_until(b'\n', &mut buf) => Some(res),
        };
        match result {
            None => {
                buf.extend_from_slice(reader.buffer());
                deliver_buffered_lines(&mut buf, &state, stderr);
                break;
            }
            Some(Ok(0)) => break,
            Some(Ok(_)) => {
                if !deliver_line(&mut buf, &state, stderr) {
                    break;
                }
            }
            Some(Err(_)) => break,
        }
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

    /// Spawn a background process. Returns a UUID handle immediately.
    ///
    /// The command must have stdout/stderr set to `Stdio::piped()` before calling.
    /// The owner is checked before the process starts and again once the
    /// handle is registered, so a stop landing between the two kills the
    /// process and removes the registration instead of returning `Ok` for
    /// a run that is stopping. Reader tasks buffer output lines; a
    /// watcher task collects exit status.
    pub fn spawn_background(
        &mut self,
        command: Command,
        cmd_display: String,
        timeout: Option<Duration>,
        tracer: Option<Tracer>,
    ) -> Result<HandleId, String> {
        self.spawn_background_in(command, cmd_display, timeout, tracer, None)
    }

    /// [`spawn_background`], starting the process in `working_dir` (#904).
    pub fn spawn_background_in(
        &mut self,
        mut command: Command,
        cmd_display: String,
        timeout: Option<Duration>,
        tracer: Option<Tracer>,
        working_dir: Option<PathBuf>,
    ) -> Result<HandleId, String> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err("background command requires a Tokio runtime".to_string());
        }
        if self.owner.as_ref().is_some_and(|owner| owner.is_stopped()) {
            return Err("run stopped".to_string());
        }

        let mut process =
            crate::runtime::process_group::start(&mut command, working_dir.as_deref())
                .map_err(|e| format!("background command failed to spawn: {}", e))?;

        let handle_id = Uuid::new_v4().to_string();

        // Take piped streams from the child
        let Some(child_stdout) = process.take_stdout() else {
            process.kill();
            drop(process);
            return Err("child stdout not piped".to_string());
        };
        let Some(child_stderr) = process.take_stderr() else {
            process.kill();
            drop(process);
            return Err("child stderr not piped".to_string());
        };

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
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut reader_joins = Vec::new();

        // Spawn stdout reader task
        if let Some(reader) = self.spawn_task(read_output(
            child_stdout,
            Arc::clone(&state),
            stop_rx.clone(),
            false,
        )) {
            reader_joins.push(reader);
        }

        // Spawn stderr reader task
        if let Some(reader) =
            self.spawn_task(read_output(child_stderr, Arc::clone(&state), stop_rx, true))
        {
            reader_joins.push(reader);
        }

        // Spawn watcher task — handles: natural exit, cancel, and timeout
        let state_for_wait = Arc::clone(&state);
        let timeout_dur = timeout;
        let handle_for_trace = handle_id.clone();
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

            let outcome = tokio::select! {
                exit = process.wait() => match exit {
                    Ok(status) => ProcessStatus::Completed {
                        exit_code: status.code().unwrap_or(-1),
                        success: status.success(),
                    },
                    Err(_) => ProcessStatus::Completed {
                        exit_code: -1,
                        success: false,
                    },
                },
                _ = kill_rx => ProcessStatus::Cancelled,
                _ = timeout_fut => ProcessStatus::TimedOut,
            };
            let success = matches!(&outcome, ProcessStatus::Completed { success: true, .. });
            if matches!(&outcome, ProcessStatus::Cancelled | ProcessStatus::TimedOut) {
                process.kill();
                let _ = process.wait().await;
            }
            drain_readers(&mut reader_joins, &stop_tx).await;
            state_for_wait.lock().unwrap().status = outcome;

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

        // A stop between the pre-start check and the registration must not
        // leave a live process behind an `Ok`: kill it through the watcher,
        // which stays registered so that cleanup can wait for it.
        if self.owner.as_ref().is_some_and(|owner| owner.is_stopped()) {
            if let Some(tx) = self.kill_senders.remove(&handle_id) {
                let _ = tx.send(());
            }
            self.processes.remove(&handle_id);
            return Err("run stopped".to_string());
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
    process: Option<crate::runtime::process_group::ProcessGroup>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    owner: Option<RunOwner>,
}

impl ChildGuard {
    fn disarm(&mut self) {
        self.process = None;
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
        let Some(mut process) = self.process.take() else {
            return;
        };
        process.kill();
        if let Some(owner) = self.owner.take() {
            let _ = owner.spawn_cleanup(async move {
                let _ = process.wait().await;
            });
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = process.wait().await;
            });
        }
    }
}

/// Run a foreground command and capture its output. Pipes are read to the end
/// before the leader is reaped, so its group is never signalled after reaping.
/// On timeout or cancellation the group is killed before the exit is awaited.
pub async fn run_foreground(
    cmd: tokio::process::Command,
    timeout: Option<Duration>,
    owner: Option<&RunOwner>,
) -> Result<std::process::Output, ForegroundError> {
    run_foreground_in(cmd, None, timeout, owner).await
}

/// [`run_foreground`], starting the process in `working_dir` (#904).
pub async fn run_foreground_in(
    mut cmd: tokio::process::Command,
    working_dir: Option<&Path>,
    timeout: Option<Duration>,
    owner: Option<&RunOwner>,
) -> Result<std::process::Output, ForegroundError> {
    if owner.is_some_and(RunOwner::is_stopped) {
        return Err(ForegroundError::Stopped);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut process = crate::runtime::process_group::start(&mut cmd, working_dir)
        .map_err(ForegroundError::Spawn)?;
    let stdout = process.take_stdout().expect("piped stdout");
    let stderr = process.take_stderr().expect("piped stderr");
    let mut guard = ChildGuard {
        process: Some(process),
        stdout: Some(stdout),
        stderr: Some(stderr),
        owner: owner.cloned(),
    };

    let wait = async {
        let process = guard.process.as_mut().expect("process present");
        let stdout = guard.stdout.as_mut().expect("piped stdout");
        let stderr = guard.stderr.as_mut().expect("piped stderr");
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let (stdout_res, stderr_res) = tokio::join!(
            stdout.read_to_end(&mut stdout_buf),
            stderr.read_to_end(&mut stderr_buf),
        );
        stdout_res.map_err(ForegroundError::Wait)?;
        stderr_res.map_err(ForegroundError::Wait)?;
        let status = process.wait().await.map_err(ForegroundError::Wait)?;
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

    /// Returns `bytes` in one poll, then stays pending. Optionally sends the
    /// stop signal or a read notification during that first poll.
    struct BurstThenPending {
        bytes: Vec<u8>,
        read: bool,
        stop: Option<tokio::sync::watch::Sender<bool>>,
        read_tx: Option<std::sync::mpsc::SyncSender<()>>,
    }

    impl tokio::io::AsyncRead for BurstThenPending {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            out: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if this.read {
                return std::task::Poll::Pending;
            }
            this.read = true;
            out.put_slice(&this.bytes);
            if let Some(stop) = this.stop.take() {
                let _ = stop.send(true);
            }
            if let Some(tx) = this.read_tx.take() {
                let _ = tx.try_send(());
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// `read_output` must deliver lines already buffered inside its `BufReader`
    /// when the stop signal wins `select!`, including a partial tail (#665).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_output_delivers_lines_buffered_before_stop() {
        const RUNS: usize = 50;
        const WAIT: Duration = Duration::from_secs(5);
        let bytes = b"first\nsecond\nthird\npart".to_vec();
        let expected: Vec<String> = ["first", "second", "third", "part"]
            .into_iter()
            .map(str::to_string)
            .collect();

        for run in 0..RUNS {
            let mgr = manager_in(ProcessStatus::Running);
            let state = Arc::clone(&mgr.processes["h"]);
            drop(mgr);
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let stream = BurstThenPending {
                bytes: bytes.clone(),
                read: false,
                stop: Some(stop_tx),
                read_tx: None,
            };
            let handle = tokio::spawn(read_output(stream, Arc::clone(&state), stop_rx, false));
            tokio::time::timeout(WAIT, handle)
                .await
                .unwrap_or_else(|_| panic!("first variant run {run} timed out"))
                .expect("read_output task");
            let got = state.lock().unwrap().stdout_buf.clone();
            assert_eq!(got, expected, "first variant run {run}");
        }

        for run in 0..RUNS {
            let mgr = manager_in(ProcessStatus::Running);
            let state = Arc::clone(&mgr.processes["h"]);
            drop(mgr);
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let (read_tx, read_rx) = std::sync::mpsc::sync_channel(1);
            let stream = BurstThenPending {
                bytes: bytes.clone(),
                read: false,
                stop: None,
                read_tx: Some(read_tx),
            };
            let guard = state.lock().unwrap();
            let handle = tokio::spawn(read_output(stream, Arc::clone(&state), stop_rx, false));
            read_rx
                .recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("second variant run {run}: stream was not polled"));
            stop_tx.send(true).unwrap();
            drop(guard);
            tokio::time::timeout(WAIT, handle)
                .await
                .unwrap_or_else(|_| panic!("second variant run {run} timed out"))
                .expect("read_output task");
            let got = state.lock().unwrap().stdout_buf.clone();
            assert_eq!(got, expected, "second variant run {run}");
        }
    }

    /// The record and every one of its fields carry the same confidence.
    fn assert_confidence(cv: &ConfidentValue, expected: f32, label: &str) {
        assert_eq!(cv.confidence, Some(expected), "{} record", label);
        let fields = record_fields(cv);
        assert!(!fields.is_empty(), "{} record has no fields", label);
        for (name, field) in fields {
            assert_eq!(field.confidence, Some(expected), "{} field {}", label, name);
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

    /// Wait until the process has exited and been reaped (bounded).
    #[cfg(unix)]
    fn wait_process_gone(pid: i32) {
        let deadline = Instant::now() + TEST_WAIT_LIMIT;
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "child process {pid} never exited"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(unix)]
    struct KillPid(i32);

    #[cfg(unix)]
    impl Drop for KillPid {
        fn drop(&mut self) {
            if self.0 > 0 {
                let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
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
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::task::yield_now().await;
        }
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

    /// With no runtime, `spawn_background` must refuse before the process
    /// starts, leaving nothing registered. Fails without the pre-start
    /// runtime check: the process runs and a handle is returned.
    #[cfg(unix)]
    #[test]
    fn spawn_background_requires_a_runtime_before_starting() {
        use crate::runtime::task_owner::RunOwner;

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());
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
            .spawn_background(command, "no runtime".to_string(), None, None)
            .unwrap_err();
        assert_eq!(err, "background command requires a Tokio runtime");
        assert!(
            !marker.exists(),
            "a background command ran without a runtime"
        );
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

    /// How long after the child is gone the test releases the grandchild's
    /// newline. This leaves most of `READER_DRAIN_TIMEOUT` unused for the
    /// reader to deliver `ready` before the drain bound.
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
        pid_file: &std::path::Path,
        timeout: Option<Duration>,
    ) -> (HandleId, Arc<Mutex<ProcessState>>) {
        // The pipe holder sits in a session of its own, outside the command's
        // group, so the group SIGKILL does not take it: it holds the pipe and
        // writes the late newline as the test asks.
        let holder_ready = pid_file.with_extension("holder-ready");
        let _ = std::fs::remove_file(&holder_ready);
        const HOLDER: &str = r#"perl -MPOSIX=setsid -e 'POSIX::setsid() != -1 or die "setsid: $!"; open(my $m, ">", $ARGV[1]) or die; close $m; $SIG{ALRM}=sub { exit 1 }; alarm 30; open(my $f, "<", $ARGV[0]) or die; <$f>; print "\n";' "$1" "$3" &"#;
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(format!(
                r#"{HOLDER} while [ ! -e "$3" ]; do sleep 0.005; done; echo "$$ $!" > "$2"; printf 'first\nready' | cat; exec sleep 600"#
            ))
            .arg("sh")
            .arg(go)
            .arg(pid_file)
            .arg(&holder_ready);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let handle = mgr
            .spawn_background(command, "first/ready; sleep".to_string(), timeout, None)
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        (handle, state)
    }

    /// Read the direct child and grandchild pids written by a fixture.
    #[cfg(unix)]
    fn read_pids(path: &std::path::Path) -> (i32, i32) {
        let text = std::fs::read_to_string(path).expect("read pid file");
        let mut pids = text.split_whitespace().map(|s| s.parse::<i32>().unwrap());
        (
            pids.next().expect("direct child pid"),
            pids.next().expect("grandchild pid"),
        )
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

    /// Wait until the direct child is gone, wait `LATE_NEWLINE_DELAY`, then
    /// release the grandchild's newline. The terminal status now comes after
    /// the drain, so the child's exit is the trigger that the newline arrives
    /// while the reader is still draining.
    #[cfg(unix)]
    fn release_newline_when_child_gone(
        pid: i32,
        go: std::path::PathBuf,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            wait_process_gone(pid);
            std::thread::sleep(LATE_NEWLINE_DELAY);
            write_fifo_line(&go);
        })
    }

    /// Poll a process state until it leaves `Running`. Bounded so a hang fails
    /// the test instead of hanging it.
    #[cfg(unix)]
    async fn poll_terminal(state: &Arc<Mutex<ProcessState>>) -> ProcessStatus {
        let deadline = Instant::now() + TEST_WAIT_LIMIT;
        loop {
            let status = state.lock().unwrap().status.clone();
            if status != ProcessStatus::Running {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "process status never left Running"
            );
            tokio::task::yield_now().await;
        }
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
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) = spawn_partial_line(&mut mgr, &go, &pid_file, None);

        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        let release = release_newline_when_child_gone(direct_pid, go);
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
    /// (issue #659). The 2 s timeout leaves room for the detached holder to
    /// start under load; the newline follows 20 ms after the status turns
    /// `TimedOut`: by then the pre-fix watcher has already aborted the readers,
    /// while the drain still has 180 ms to run. Without the fix `ready` is lost.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn timeout_keeps_output_the_reader_has_not_delivered_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) =
            spawn_partial_line(&mut mgr, &go, &pid_file, Some(Duration::from_secs(2)));

        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        let release = release_newline_when_child_gone(direct_pid, go);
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

    /// Status polled until terminal, then one `output()` call, must contain the
    /// whole tail for a natural exit. The grandchild withholds `tail` until the
    /// direct child is gone, so the base watcher publishes `completed` before
    /// the reader can deliver it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_poll_then_output_has_exit_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"{ read _ < "$1"; printf 'tail\n'; } & echo "$$ $!" > "$2"; echo early; exit 0"#)
            .arg("sh")
            .arg(&go)
            .arg(&pid_file);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let mut mgr = CommandManager::new();
        let handle = mgr
            .spawn_background(command, "early; tail".to_string(), None, None)
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        assert_eq!(first_stdout_line_bounded(&state).await, "early");

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        let release = release_newline_when_child_gone(direct_pid, go);

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        release.join().expect("release thread");

        assert_eq!(
            status,
            ProcessStatus::Completed {
                exit_code: 0,
                success: true
            }
        );
        assert!(
            output.lines().any(|line| line == "early") && output.lines().any(|line| line == "tail"),
            "terminal exit status lost the tail: {output:?}"
        );
        drop(mgr);
    }

    /// Status polled until terminal, then one `output()` call, must contain the
    /// whole tail for a cancel. The newline arrives only after the child is
    /// gone, so the base watcher publishes `cancelled` before the reader can
    /// deliver `ready`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_poll_then_output_has_cancel_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) = spawn_partial_line(&mut mgr, &go, &pid_file, None);
        assert_eq!(first_stdout_line_bounded(&state).await, "first");

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        let release = release_newline_when_child_gone(direct_pid, go);
        mgr.cancel(&handle).unwrap();

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        release.join().expect("release thread");

        assert_eq!(status, ProcessStatus::Cancelled);
        assert!(
            output.lines().any(|line| line == "first")
                && output.lines().any(|line| line == "ready"),
            "terminal cancel status lost the tail: {output:?}"
        );
        drop(mgr);
    }

    /// The timeout outcome owes the same terminal-status ordering: poll until
    /// terminal, then one `output()` call must contain `ready`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_poll_then_output_has_timeout_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) =
            spawn_partial_line(&mut mgr, &go, &pid_file, Some(Duration::from_secs(2)));
        assert_eq!(first_stdout_line_bounded(&state).await, "first");

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        let release = release_newline_when_child_gone(direct_pid, go);

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        release.join().expect("release thread");

        assert_eq!(status, ProcessStatus::TimedOut);
        assert!(
            output.lines().any(|line| line == "first")
                && output.lines().any(|line| line == "ready"),
            "terminal timeout status lost the tail: {output:?}"
        );
        drop(mgr);
    }

    /// A cancel that arrives while a naturally finished command is still
    /// draining its readers must not change the outcome chosen by the watcher.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_drain_keeps_completed_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"{ read _ < "$1"; printf 'tail\n'; } & echo "$$ $!" > "$2"; echo early; exit 0"#)
            .arg("sh")
            .arg(&go)
            .arg(&pid_file);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let mut mgr = CommandManager::new();
        let handle = mgr
            .spawn_background(command, "early; tail".to_string(), None, None)
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        assert_eq!(first_stdout_line_bounded(&state).await, "early");

        let (direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        wait_process_gone(direct_pid);
        let status = state.lock().unwrap().status.clone();
        assert_eq!(
            status,
            ProcessStatus::Running,
            "the drain window closed before cancel"
        );

        mgr.cancel(&handle).unwrap();
        write_fifo_line(&go);
        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        assert_eq!(
            status,
            ProcessStatus::Completed {
                exit_code: 0,
                success: true
            }
        );
        assert!(
            output.lines().any(|line| line == "early") && output.lines().any(|line| line == "tail"),
            "cancel during drain lost the finished command's tail: {output:?}"
        );
        drop(mgr);
    }

    /// A grandchild that holds the pipes after a natural exit must not keep the
    /// readers alive past the drain bound; status becomes `completed` within
    /// the bound, no reader task is left, and a later write is not captured
    /// (#661, #665).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn natural_exit_stops_readers_when_grandchild_holds_pipes() {
        use crate::runtime::task_owner::RunOwner;

        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let done = tmp.path().join("done.fifo");
        mkfifo(&done);
        let pid_file = tmp.path().join("pids");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(
                r#"trap '' PIPE; { read _ < "$1"; printf 'late\n'; echo done > "$2"; sleep 600; } & echo "$$ $!" > "$3"; echo early; exit 0"#,
            )
            .arg("sh")
            .arg(&go)
            .arg(&done)
            .arg(&pid_file);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let owner = RunOwner::new();
        let mut mgr = CommandManager::new().with_owner(owner.clone());
        let handle = mgr
            .spawn_background(
                command,
                "background with grandchild".to_string(),
                None,
                None,
            )
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        assert_eq!(first_stdout_line_bounded(&state).await, "early");

        let (_direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);

        let start = Instant::now();
        let status = poll_terminal(&state).await;
        let elapsed = start.elapsed();
        assert_eq!(
            status,
            ProcessStatus::Completed {
                exit_code: 0,
                success: true
            }
        );
        assert!(
            elapsed <= READER_DRAIN_TIMEOUT + Duration::from_millis(100),
            "status took {elapsed:?} after a natural exit with grandchild pipes"
        );
        assert!(
            yield_until(|| owner.running() == 0).await,
            "owner still has {} task(s) after terminal status",
            owner.running()
        );

        let before = output_stdout(&mgr, &handle);
        write_fifo_line(&go);
        let done_path = done.clone();
        tokio::time::timeout(
            TEST_WAIT_LIMIT,
            tokio::task::spawn_blocking(move || {
                std::fs::read_to_string(&done_path).expect("read done fifo")
            }),
        )
        .await
        .expect("grandchild did not write done within the limit")
        .expect("done fifo reader");

        let after = output_stdout(&mgr, &handle);
        assert_eq!(
            before, after,
            "output changed after the terminal status was published"
        );
        assert!(!after.contains("late"));
        drop(mgr);
    }

    /// A partial last line without a newline that the reader already consumed
    /// survives a cancel stop at the drain bound (#665).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_keeps_partial_line_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) = spawn_partial_line(&mut mgr, &go, &pid_file, None);
        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let (_direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);
        mgr.cancel(&handle).unwrap();

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        assert_eq!(status, ProcessStatus::Cancelled);
        assert!(
            output.lines().any(|line| line == "first")
                && output.lines().any(|line| line == "ready"),
            "cancel dropped the partial line: {output:?}"
        );
        drop(mgr);
    }

    /// A partial last line without a newline survives a timeout stop at the
    /// drain bound (#665).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_keeps_partial_line_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let go = tmp.path().join("go.fifo");
        mkfifo(&go);
        let pid_file = tmp.path().join("pids");
        let mut mgr = CommandManager::new();
        let (handle, state) =
            spawn_partial_line(&mut mgr, &go, &pid_file, Some(Duration::from_secs(2)));
        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let (_direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        assert_eq!(status, ProcessStatus::TimedOut);
        assert!(
            output.lines().any(|line| line == "first")
                && output.lines().any(|line| line == "ready"),
            "timeout dropped the partial line: {output:?}"
        );
        drop(mgr);
    }

    /// A partial last line without a newline survives a natural-exit stop at
    /// the drain bound while a grandchild holds the pipe open (#665).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn natural_exit_keeps_partial_line_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pids");
        let mut command = tokio::process::Command::new("sh");
        command.kill_on_drop(true);
        command
            .arg("-c")
            .arg(r#"sleep 600 & echo "$$ $!" > "$1"; printf 'first\nready' | cat; exit 0"#)
            .arg("sh")
            .arg(&pid_file);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        let mut mgr = CommandManager::new();
        let handle = mgr
            .spawn_background(command, "partial; exit".to_string(), None, None)
            .unwrap();
        let state = Arc::clone(&mgr.processes[&handle]);
        assert_eq!(first_stdout_line_bounded(&state).await, "first");
        assert_eq!(state.lock().unwrap().stdout_buf, vec!["first".to_string()]);

        let (_direct_pid, grandchild_pid) = read_pids(&pid_file);
        let _grandchild = KillPid(grandchild_pid);

        let status = poll_terminal(&state).await;
        let output = output_stdout(&mgr, &handle);
        assert_eq!(
            status,
            ProcessStatus::Completed {
                exit_code: 0,
                success: true
            }
        );
        assert!(
            output.lines().any(|line| line == "first")
                && output.lines().any(|line| line == "ready"),
            "natural exit dropped the partial line: {output:?}"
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
        let mut leftover = KillPid(leftover_pid);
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
        wait_process_gone(leftover_pid);
        leftover.0 = 0;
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
        let mut leftover = KillPid(leftover_pid);
        let watchers = mgr.take_watchers();
        assert_eq!(watchers.len(), 1);
        drop(mgr);

        for watcher in watchers {
            tokio::time::timeout(TEST_WAIT_LIMIT, watcher)
                .await
                .expect("watcher did not finish")
                .expect("watcher should finish cleanly");
        }
        assert_eq!(
            state.lock().unwrap().status,
            ProcessStatus::Cancelled,
            "watcher did not finish the process after manager drop"
        );
        assert_process_gone(direct_pid);
        wait_process_gone(leftover_pid);
        leftover.0 = 0;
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
        let mut leftover = KillPid(leftover_pid);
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
        wait_process_gone(leftover_pid);
        leftover.0 = 0;
    }
}
