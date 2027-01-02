// FORGE session adapter — config-driven CLI driver for external agents (issue #191)
//
// A single generic SessionDriver implementation that reads AdapterConfig
// (parsed from ADAPTER.toml) and handles process spawning, stdin piping,
// stdout parsing, and result extraction for any CLI agent.

use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::runtime::adapter_loader::{
    extract_json_path, AdapterConfig, OutputFormat, PromptDelivery,
};
use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::session_manager::{
    SessionConfig, SessionController, SessionDriver, SessionDriverEvent, SessionRuntimeHandle,
    SessionState,
};

// ── Command building ─────────────────────────────────────────

/// A CLI command ready to be spawned.
#[derive(Debug, Clone)]
pub struct CliCommand {
    pub program: String,
    pub args: Vec<String>,
    pub stdin_payload: Option<String>,
    /// Working directory for sandbox isolation (issue #194).
    pub working_dir: Option<String>,
}

/// Build the CLI command for starting a new session.
pub fn build_command(adapter: &AdapterConfig, config: &SessionConfig) -> CliCommand {
    let mut args = adapter.args.clone();

    // Map SessionConfig fields to adapter flags
    if !config.tools.is_empty() {
        if let Some(flag) = adapter.flags.get("tools") {
            args.push(flag.clone());
            args.push(config.tools.join(","));
        }
    }

    if let Some(budget) = config.budget_usd {
        if let Some(flag) = adapter.flags.get("budget") {
            args.push(flag.clone());
            args.push(format!("{}", budget));
        }
    }

    // Permission mode selection
    if let Some(ref perms) = adapter.permissions {
        let has_write_tools = config
            .tools
            .iter()
            .any(|t| perms.readwrite_tools.iter().any(|rw| t == rw));

        if has_write_tools {
            args.extend(perms.readwrite_args.iter().cloned());
        } else {
            args.extend(perms.readonly_args.iter().cloned());
        }
    }

    // Prompt delivery
    let stdin_payload = match &adapter.prompt_delivery {
        PromptDelivery::Stdin => config.prompt.clone(),
        PromptDelivery::Positional => {
            if let Some(ref prompt) = config.prompt {
                args.push(prompt.clone());
            }
            None
        }
        PromptDelivery::Flag(flag) => {
            if let Some(ref prompt) = config.prompt {
                args.push(flag.clone());
                args.push(prompt.clone());
            }
            None
        }
    };

    CliCommand {
        program: adapter.command.clone(),
        args,
        stdin_payload,
        working_dir: config.working_dir.as_ref().map(|dir| format!("{}", dir)),
    }
}

/// Build the CLI command for resuming an existing session.
pub fn build_resume_command(adapter: &AdapterConfig, state: &SessionState) -> Option<CliCommand> {
    let resume = adapter.resume.as_ref()?;
    let external_id = state.external_session_id.as_ref()?;

    let mut args = Vec::new();

    if let Some(ref resume_args) = resume.args {
        // Positional resume: e.g., codex exec resume <id>
        args.extend(resume_args.iter().cloned());
        args.push(external_id.clone());
        // Add output format flags from base args (e.g., --json)
        for arg in &adapter.args {
            if arg.starts_with("--") {
                args.push(arg.clone());
            }
        }
    } else {
        // Flag-based resume: e.g., claude --resume <id>
        let flag = resume.flag.as_ref()?;
        args.extend(adapter.args.iter().cloned());
        args.push(flag.clone());
        args.push(external_id.clone());
    }

    // If there's a follow-up prompt, add it
    let stdin_payload = match &adapter.prompt_delivery {
        PromptDelivery::Stdin => state.config.prompt.clone(),
        PromptDelivery::Positional => {
            if let Some(ref prompt) = state.config.prompt {
                args.push(prompt.clone());
            }
            None
        }
        PromptDelivery::Flag(flag) => {
            if let Some(ref prompt) = state.config.prompt {
                args.push(flag.clone());
                args.push(prompt.clone());
            }
            None
        }
    };

    Some(CliCommand {
        program: adapter.command.clone(),
        args,
        stdin_payload,
        working_dir: state
            .config
            .working_dir
            .as_ref()
            .map(|dir| format!("{}", dir)),
    })
}

// ── Output parsing ───────────────────────────────────────────

/// Parse a single stdout line for progress events.
pub fn parse_line(adapter: &AdapterConfig, line: &str) -> Option<SessionDriverEvent> {
    let progress = adapter.progress.as_ref()?;

    let json: serde_json::Value = serde_json::from_str(line).ok()?;
    let event_type = json.get(&progress.event_field)?.as_str()?;

    if progress.progress_types.iter().any(|t| t == event_type) {
        let payload = ConfidentValue::from_skill(
            Value::Text(line.to_string()),
            adapter.result_mapping.confidence_default,
        );
        return Some(SessionDriverEvent::Progress {
            payload,
            cost_delta_usd: 0.0,
        });
    }

    None
}

/// Parse the final collected output after the process exits.
pub fn parse_final(
    adapter: &AdapterConfig,
    stdout: &str,
    _stderr: &str,
    exit_code: Option<i32>,
) -> Result<(ConfidentValue, Option<String>), String> {
    // Non-zero exit code is a failure — try to extract a meaningful error
    // message from the output before returning the generic code error.
    if let Some(code) = exit_code {
        if code != 0 {
            // Try to find an error message in stdout JSONL events
            let error_msg = extract_error_from_output(stdout, _stderr);
            return Err(match error_msg {
                Some(msg) => format!("adapter '{}' failed: {}", adapter.name, msg),
                None => format!("adapter '{}' exited with code {}", adapter.name, code),
            });
        }
    }

    // Find the result JSON based on output format
    let result_json = match adapter.output_format {
        OutputFormat::Json => {
            // Single JSON object
            serde_json::from_str::<serde_json::Value>(stdout.trim()).ok()
        }
        OutputFormat::StreamJson => {
            // JSONL with typed events — find the result event
            find_result_event(adapter, stdout)
        }
        OutputFormat::Jsonl => {
            // JSONL — find the last matching result event
            find_result_event(adapter, stdout)
        }
        OutputFormat::Text => None,
    };

    let mut fields: HashMap<String, ConfidentValue> = HashMap::new();
    let rm = &adapter.result_mapping;
    let conf = rm.confidence_default.min(0.99); // Principle I cap

    // Extract fields from JSON if available
    let mut external_session_id = None;

    if let Some(ref json) = result_json {
        // Check success condition
        if let Some(ref progress) = adapter.progress {
            if let (Some(ref sf), Some(ref sv)) = (&progress.success_field, &progress.success_value)
            {
                if let Some(actual) = json.get(sf).and_then(|v| v.as_str()) {
                    if actual != sv.as_str() {
                        return Err(format!(
                            "adapter '{}': {} = '{}' (expected '{}')",
                            adapter.name, sf, actual, sv
                        ));
                    }
                }
            }
        }

        // Map result fields to AgentResult
        if let Some(ref path) = rm.plan {
            if let Some(val) = extract_json_path(json, path) {
                if let Some(s) = val.as_str() {
                    fields.insert(
                        "plan".to_string(),
                        ConfidentValue::from_skill(Value::Text(s.to_string()), conf),
                    );
                }
            }
        }

        if let Some(ref path) = rm.patch_summary {
            if let Some(val) = extract_json_path(json, path) {
                if let Some(s) = val.as_str() {
                    fields.insert(
                        "patch_summary".to_string(),
                        ConfidentValue::from_skill(Value::Text(s.to_string()), conf),
                    );
                }
            }
        }

        if let Some(ref path) = rm.files_changed {
            if let Some(val) = extract_json_path(json, path) {
                if let Some(arr) = val.as_array() {
                    let items: Vec<ConfidentValue> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| ConfidentValue::from_skill(Value::Text(s.to_string()), conf))
                        .collect();
                    fields.insert(
                        "files_changed".to_string(),
                        ConfidentValue::from_skill(Value::Array(items), conf),
                    );
                }
            }
        }

        if let Some(ref path) = rm.cost_usd {
            if let Some(val) = extract_json_path(json, path) {
                if let Some(n) = val.as_f64() {
                    fields.insert(
                        "cost_usd".to_string(),
                        ConfidentValue::from_skill(Value::Number(n), conf),
                    );
                }
            }
        }

        if let Some(ref path) = rm.session_id {
            if let Some(val) = extract_json_path(json, path) {
                if let Some(s) = val.as_str() {
                    external_session_id = Some(s.to_string());
                }
            }
        }

        // Metadata fields
        let mut meta_fields: HashMap<String, ConfidentValue> = HashMap::new();
        for (key, path) in &rm.metadata {
            if let Some(val) = extract_json_path(json, path) {
                let cv = match val {
                    serde_json::Value::Number(n) => {
                        ConfidentValue::from_skill(Value::Number(n.as_f64().unwrap_or(0.0)), conf)
                    }
                    serde_json::Value::String(s) => {
                        ConfidentValue::from_skill(Value::Text(s), conf)
                    }
                    serde_json::Value::Bool(b) => ConfidentValue::from_skill(Value::Bool(b), conf),
                    _ => ConfidentValue::from_skill(Value::Text(val.to_string()), conf),
                };
                meta_fields.insert(key.clone(), cv);
            }
        }
        // Inject pending verification contract with implicit claims (#203)
        let implicit_claims = crate::runtime::verification::extract_implicit_claims(&fields);
        crate::runtime::verification::inject_pending_verification(
            &mut meta_fields,
            implicit_claims,
        );

        fields.insert(
            "metadata".to_string(),
            ConfidentValue::from_skill(Value::Record(meta_fields), conf),
        );
    } else {
        // Text fallback: entire stdout becomes the plan field
        if !stdout.trim().is_empty() {
            fields.insert(
                "plan".to_string(),
                ConfidentValue::from_skill(Value::Text(stdout.trim().to_string()), conf),
            );
        }
    }

    // Set confidence
    fields.insert(
        "confidence".to_string(),
        ConfidentValue::from_skill(Value::Number(conf as f64), conf),
    );

    let result = ConfidentValue::from_agent_result(fields);
    Ok((result, external_session_id))
}

/// Find the result event in JSONL output based on adapter progress config.
fn find_result_event(adapter: &AdapterConfig, stdout: &str) -> Option<serde_json::Value> {
    let progress = adapter.progress.as_ref()?;
    let result_type = progress.result_type.as_ref()?;

    let mut last_match = None;
    for line in stdout.lines() {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(event_type) = json.get(&progress.event_field).and_then(|v| v.as_str()) {
                if event_type == result_type {
                    last_match = Some(json);
                }
            }
        }
    }
    last_match
}

/// Try to extract a human-readable error message from CLI output.
///
/// Checks JSONL events for `"type": "error"` or `"type": "turn.failed"`,
/// then falls back to stderr content.
fn extract_error_from_output(stdout: &str, stderr: &str) -> Option<String> {
    // Check JSONL events for error messages
    for line in stdout.lines() {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(line) {
            // Direct error event: {"type": "error", "message": "..."}
            if json.get("type").and_then(|v| v.as_str()) == Some("error") {
                if let Some(msg) = json.get("message").and_then(|v| v.as_str()) {
                    return Some(msg.to_string());
                }
            }
            // Nested error: {"type": "turn.failed", "error": {"message": "..."}}
            if let Some(err_obj) = json.get("error") {
                if let Some(msg) = err_obj.get("message").and_then(|v| v.as_str()) {
                    return Some(msg.to_string());
                }
                // Error as string
                if let Some(msg) = err_obj.as_str() {
                    return Some(msg.to_string());
                }
            }
        }
    }

    // Fall back to stderr if non-empty
    let trimmed = stderr.trim();
    if !trimmed.is_empty() {
        // Take first meaningful line
        return trimmed.lines().next().map(|s| s.to_string());
    }

    None
}

// ── Process controller ───────────────────────────────────────

/// Upper bound on how long the output readers may take to drain after exit,
/// matching `command_manager::READER_DRAIN_TIMEOUT` (#763).
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Maximum bytes read after the post-exit stop signal: the largest pipe size an
/// unprivileged process can set on Linux, enough for everything the agent wrote
/// before exiting (#763).
const STOP_READ_LIMIT: usize = 1024 * 1024;

enum ControlRequest {
    Cancel {
        reply: oneshot::Sender<Result<(), String>>,
    },
    Kill {
        reply: oneshot::Sender<Result<(), String>>,
    },
}

enum OwnerEvent {
    Exit(Result<ExitStatus, String>),
    Request(Option<ControlRequest>),
}

type ProcessOutcome = Result<ExitStatus, String>;

/// Controls a running CLI process (cancel via SIGINT, kill via SIGKILL).
pub struct ProcessController {
    requests: mpsc::UnboundedSender<ControlRequest>,
    outcome: watch::Receiver<Option<ProcessOutcome>>,
}

impl ProcessController {
    pub fn new(process: crate::runtime::process_group::ProcessGroup) -> Self {
        let (requests, requests_rx) = mpsc::unbounded_channel();
        let (outcome_tx, outcome_rx) = watch::channel(None);
        tokio::spawn(run_process_owner(process, requests_rx, outcome_tx));
        Self {
            requests,
            outcome: outcome_rx,
        }
    }

    async fn request(
        &self,
        make_request: impl FnOnce(oneshot::Sender<Result<(), String>>) -> ControlRequest,
        on_outcome: impl Fn(ProcessOutcome) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(outcome) = self.outcome.borrow().clone() {
            return on_outcome(outcome);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = self.requests.send(make_request(reply_tx)).is_ok();
        let reply = if sent { reply_rx.await.ok() } else { None };
        match reply {
            Some(result) => result,
            None => match self.outcome.borrow().clone() {
                Some(outcome) => on_outcome(outcome),
                None => Err("process owner is gone".to_string()),
            },
        }
    }
}

#[async_trait]
impl SessionController for ProcessController {
    async fn request_cancel(&self) -> Result<(), String> {
        self.request(|reply| ControlRequest::Cancel { reply }, |_| Ok(()))
            .await
    }

    async fn force_kill(&self) -> Result<(), String> {
        self.request(
            |reply| ControlRequest::Kill { reply },
            |outcome| outcome.map(|_| ()),
        )
        .await
    }
}

/// Owns the `Child` until it exits. All signalling, killing and reaping happen
/// here, and the exit outcome is published once through the watch channel.
async fn run_process_owner(
    mut process: crate::runtime::process_group::ProcessGroup,
    mut requests: mpsc::UnboundedReceiver<ControlRequest>,
    outcome_tx: watch::Sender<Option<ProcessOutcome>>,
) {
    let mut outcome: Option<ProcessOutcome> = None;

    while outcome.is_none() {
        let event = tokio::select! {
            status = process.wait() => OwnerEvent::Exit(status.map_err(|e| e.to_string())),
            request = requests.recv() => OwnerEvent::Request(request),
        };
        match event {
            OwnerEvent::Exit(status) => {
                outcome = Some(status.clone());
                let _ = outcome_tx.send(Some(status));
            }
            OwnerEvent::Request(Some(ControlRequest::Cancel { reply })) => {
                let _ = reply.send(process.interrupt());
            }
            OwnerEvent::Request(Some(ControlRequest::Kill { reply })) => {
                process.kill();
                let status = process.wait().await.map_err(|e| e.to_string());
                let reply_result = status.clone().map(|_| ());
                outcome = Some(status.clone());
                let _ = outcome_tx.send(Some(status));
                let _ = reply.send(reply_result);
            }
            OwnerEvent::Request(None) => {
                // The controller is gone: end the process and reap it.
                process.kill();
                let status = process.wait().await.map_err(|e| e.to_string());
                let _ = outcome_tx.send(Some(status));
                break;
            }
        }
    }
}

async fn read_stream<R>(
    stream: R,
    mut stop: watch::Receiver<bool>,
    mut on_line: impl FnMut(&str),
) -> String
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    let mut pending = Vec::new();
    let mut scanned = 0usize;
    let mut stopped = false;
    let mut read_after_stop = 0usize;

    loop {
        if !stopped && *stop.borrow() {
            stopped = true;
        }
        if stopped && read_after_stop >= STOP_READ_LIMIT {
            break;
        }
        let limit = if stopped {
            STOP_READ_LIMIT - read_after_stop
        } else {
            usize::MAX
        };
        let stop_wait = async {
            if !stopped {
                let _ = stop.changed().await;
            }
        };
        let filled = tokio::select! {
            biased;
            res = reader.fill_buf() => Some(res),
            _ = stop_wait => None,
        };
        let Some(filled) = filled else {
            if stopped {
                break;
            }
            stopped = true;
            continue;
        };
        let input = match filled {
            Ok([]) => break,
            Ok(input) => input,
            Err(_) => break,
        };
        let chunk_len = input.len();
        let take = chunk_len.min(limit);
        bytes.extend_from_slice(&input[..take]);
        pending.extend_from_slice(&input[..take]);
        reader.consume(take);
        deliver_buffered_lines(&mut pending, &mut scanned, &mut on_line);

        if stopped || *stop.borrow() {
            stopped = true;
            read_after_stop += take;
        }
        if take < chunk_len || (stopped && read_after_stop >= STOP_READ_LIMIT) {
            break;
        }
    }
    if !pending.is_empty() {
        on_line(&String::from_utf8_lossy(&pending));
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn deliver_buffered_lines(
    pending: &mut Vec<u8>,
    scanned: &mut usize,
    on_line: &mut impl FnMut(&str),
) {
    let mut line_start = 0;
    while let Some(pos_rel) = pending[*scanned..].iter().position(|&b| b == b'\n') {
        let pos = *scanned + pos_rel;
        let mut line = &pending[line_start..pos];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        on_line(&String::from_utf8_lossy(line));
        line_start = pos + 1;
        *scanned = line_start;
    }
    if line_start > 0 {
        pending.drain(..line_start);
    }
    *scanned = pending.len();
}

async fn drain_output_readers(
    adapter_name: &str,
    mut stdout_task: JoinHandle<String>,
    mut stderr_task: JoinHandle<String>,
    stop: watch::Sender<bool>,
) -> Result<(String, String), String> {
    let deadline = tokio::time::Instant::now() + READER_DRAIN_TIMEOUT;
    let reading_failed = |err: tokio::task::JoinError| {
        format!("adapter '{}': reading output failed: {}", adapter_name, err)
    };
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut stdout = String::new();
    let mut stderr = String::new();
    while !(stdout_done && stderr_done) {
        tokio::select! {
            res = &mut stdout_task, if !stdout_done => {
                stdout_done = true;
                stdout = res.map_err(reading_failed)?;
            }
            res = &mut stderr_task, if !stderr_done => {
                stderr_done = true;
                stderr = res.map_err(reading_failed)?;
            }
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    if !(stdout_done && stderr_done) {
        let _ = stop.send(true);
        if !stdout_done {
            stdout = stdout_task.await.map_err(reading_failed)?;
        }
        if !stderr_done {
            stderr = stderr_task.await.map_err(reading_failed)?;
        }
    }
    Ok((stdout, stderr))
}

fn spawn_reader(
    stdout: ChildStdout,
    stderr: ChildStderr,
    adapter: AdapterConfig,
    tx: mpsc::UnboundedSender<SessionDriverEvent>,
    mut outcome_rx: watch::Receiver<Option<ProcessOutcome>>,
) {
    tokio::spawn(async move {
        let (stop_tx, stop_rx) = watch::channel(false);
        let stdout_adapter = adapter.clone();
        let stdout_tx = tx.clone();
        let stdout_task = tokio::spawn(read_stream(stdout, stop_rx.clone(), move |line| {
            if let Some(event) = parse_line(&stdout_adapter, line) {
                let _ = stdout_tx.send(event);
            }
        }));
        let stderr_task = tokio::spawn(read_stream(stderr, stop_rx, |_| {}));

        while outcome_rx.borrow().is_none() {
            if outcome_rx.changed().await.is_err() {
                break;
            }
        }
        let outcome = outcome_rx.borrow().clone();
        let (collected_stdout, collected_stderr) =
            match drain_output_readers(&adapter.name, stdout_task, stderr_task, stop_tx).await {
                Ok(output) => output,
                Err(error) => {
                    let _ = tx.send(SessionDriverEvent::Failed { error });
                    return;
                }
            };

        match parse_outcome(&adapter, &collected_stdout, &collected_stderr, outcome) {
            Ok((result, _external_id)) => {
                let _ = tx.send(SessionDriverEvent::Completed { result });
            }
            Err(error) => {
                // A failed or unsuccessful process can still report its cost; do not
                // drop it (#617).
                if let Some(total_usd) = reported_cost(&adapter, &collected_stdout) {
                    let _ = tx.send(SessionDriverEvent::TotalCost { total_usd });
                }
                let _ = tx.send(SessionDriverEvent::Failed { error });
            }
        }
    });
}

fn parse_outcome(
    adapter: &AdapterConfig,
    stdout: &str,
    stderr: &str,
    outcome: Option<ProcessOutcome>,
) -> Result<(ConfidentValue, Option<String>), String> {
    match outcome {
        None => Err(format!("adapter '{}': process owner lost", adapter.name)),
        Some(Err(error)) => Err(format!("adapter '{}' wait failed: {}", adapter.name, error)),
        Some(Ok(status)) if status.success() => parse_final(adapter, stdout, stderr, Some(0)),
        Some(Ok(status)) => {
            if let Some(code) = status.code() {
                parse_final(adapter, stdout, stderr, Some(code))
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    let signal = status.signal().unwrap_or(0);
                    Err(format!(
                        "adapter '{}' ended by signal {}",
                        adapter.name, signal
                    ))
                }
                #[cfg(not(unix))]
                {
                    Err(format!("adapter '{}' ended abnormally", adapter.name))
                }
            }
        }
    }
}

// ── Config-driven session driver ─────────────────────────────

/// A SessionDriver that uses AdapterConfig to drive any CLI agent.
pub struct ConfigDrivenDriver {
    pub config: AdapterConfig,
}

impl ConfigDrivenDriver {
    pub fn new(config: AdapterConfig) -> Self {
        Self { config }
    }

    /// Spawn a CLI process and return a handle with event channel.
    async fn spawn_process(&self, cmd: CliCommand) -> Result<SessionRuntimeHandle, String> {
        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if cmd.stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        // Apply sandbox working directory (issue #194) — the process group
        // reserves the resolved directory before the spawn (#904).
        if let Some(dir) = cmd.working_dir.as_deref() {
            command.current_dir(dir);
        }
        let mut process = crate::runtime::process_group::start(&mut command)
            .map_err(|e| format!("failed to spawn '{}': {}", cmd.program, e))?;
        let stdin = process.take_stdin();
        let stdout = process.take_stdout().ok_or("failed to capture stdout")?;
        let stderr = process.take_stderr().ok_or("failed to capture stderr")?;

        let process_id = process.id();
        let controller = ProcessController::new(process);
        let reader_outcome = controller.outcome.clone();
        let prompt_outcome = controller.outcome.clone();
        let controller = Arc::new(controller);
        let (tx, rx) = mpsc::unbounded_channel();
        spawn_reader(
            stdout,
            stderr,
            self.config.clone(),
            tx.clone(),
            reader_outcome,
        );

        // Write prompt to stdin in its own task so a large prompt to an agent
        // that never reads cannot block the start (#763). The task ends with
        // the process, so a descendant holding stdin open leaves none behind.
        if let (Some(payload), Some(mut stdin)) = (cmd.stdin_payload, stdin) {
            let mut outcome = prompt_outcome;
            tokio::spawn(async move {
                tokio::select! {
                    _ = async {
                        let _ = stdin.write_all(payload.as_bytes()).await;
                        let _ = stdin.shutdown().await;
                    } => {}
                    _ = outcome.wait_for(|outcome| outcome.is_some()) => {}
                }
            });
        }

        Ok(SessionRuntimeHandle {
            external_session_id: None, // Set after first progress event with session_id
            process_id,
            events: rx,
            controller: controller as Arc<dyn SessionController>,
        })
    }
}

#[async_trait]
impl SessionDriver for ConfigDrivenDriver {
    async fn start(
        &self,
        _session_id: &str,
        config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        let cmd = build_command(&self.config, config);
        self.spawn_process(cmd).await
    }

    async fn resume(&self, state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        match build_resume_command(&self.config, state) {
            Some(cmd) => {
                let handle = self.spawn_process(cmd).await?;
                Ok(Some(handle))
            }
            None => Ok(None),
        }
    }
}

/// Extract a cost reported by a failed result event, before `parse_final`
/// returns its error (#617).
fn reported_cost(adapter: &AdapterConfig, stdout: &str) -> Option<f64> {
    let result_json = match adapter.output_format {
        OutputFormat::Json => serde_json::from_str::<serde_json::Value>(stdout.trim()).ok(),
        OutputFormat::StreamJson | OutputFormat::Jsonl => find_result_event(adapter, stdout),
        OutputFormat::Text => None,
    }?;
    let path = adapter.result_mapping.cost_usd.as_ref()?;
    extract_json_path(&result_json, path)?.as_f64()
}

// ── Tests ────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::adapter_loader::{generic_fallback_adapter, parse_adapter_toml_str};
    use std::path::Path;
    #[cfg(unix)]
    use std::time::Duration;

    fn claude_config() -> AdapterConfig {
        let content = include_str!("../../adapters/claude/ADAPTER.toml");
        parse_adapter_toml_str(content, Path::new("claude/ADAPTER.toml")).unwrap()
    }

    fn codex_config() -> AdapterConfig {
        let content = include_str!("../../adapters/codex/ADAPTER.toml");
        parse_adapter_toml_str(content, Path::new("codex/ADAPTER.toml")).unwrap()
    }

    // ── build_command tests ──────────────────────────────────

    #[test]
    fn claude_build_command_basic() {
        let adapter = claude_config();
        let session = SessionConfig::new("test", "claude");
        let cmd = build_command(&adapter, &session);

        assert_eq!(cmd.program, "claude");
        assert!(cmd.args.contains(&"--print".to_string()));
        assert!(cmd.args.contains(&"--bare".to_string()));
        assert!(cmd.args.contains(&"--output-format".to_string()));
        // No stdin payload without a prompt
        assert!(cmd.stdin_payload.is_none());
    }

    #[test]
    fn claude_build_command_with_prompt_and_tools() {
        let adapter = claude_config();
        let mut session = SessionConfig::new("test", "claude");
        session.prompt = Some("implement login page".to_string());
        session.tools = vec!["Read".to_string(), "Edit".to_string(), "Bash".to_string()];
        session.budget_usd = Some(5.0);

        let cmd = build_command(&adapter, &session);

        // Prompt goes to stdin
        assert_eq!(cmd.stdin_payload.as_deref(), Some("implement login page"));

        // Tools flag
        let tools_idx = cmd.args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(cmd.args[tools_idx + 1], "Read,Edit,Bash");

        // Budget flag
        let budget_idx = cmd
            .args
            .iter()
            .position(|a| a == "--max-budget-usd")
            .unwrap();
        assert_eq!(cmd.args[budget_idx + 1], "5");

        // Has write tools → acceptEdits
        assert!(cmd.args.contains(&"--permission-mode".to_string()));
        assert!(cmd.args.contains(&"acceptEdits".to_string()));
    }

    #[test]
    fn claude_readonly_tools_get_plan_mode() {
        let adapter = claude_config();
        let mut session = SessionConfig::new("test", "claude");
        session.tools = vec!["Read".to_string(), "Glob".to_string()];

        let cmd = build_command(&adapter, &session);
        assert!(cmd.args.contains(&"plan".to_string()));
        assert!(!cmd.args.contains(&"acceptEdits".to_string()));
    }

    #[test]
    fn codex_build_command_with_prompt() {
        let adapter = codex_config();
        let mut session = SessionConfig::new("test", "codex");
        session.prompt = Some("fix the bug".to_string());
        session.tools = vec!["Edit".to_string()];

        let cmd = build_command(&adapter, &session);

        assert_eq!(cmd.program, "codex");
        // Prompt is positional, not stdin
        assert!(cmd.stdin_payload.is_none());
        assert!(cmd.args.contains(&"fix the bug".to_string()));
        // Has write tools → full-auto
        assert!(cmd.args.contains(&"--full-auto".to_string()));
    }

    #[test]
    fn codex_readonly_gets_sandbox() {
        let adapter = codex_config();
        let mut session = SessionConfig::new("test", "codex");
        session.tools = vec!["Read".to_string()];

        let cmd = build_command(&adapter, &session);
        assert!(cmd.args.contains(&"--sandbox".to_string()));
        assert!(cmd.args.contains(&"read-only".to_string()));
    }

    #[test]
    fn generic_fallback_build_command() {
        let adapter = generic_fallback_adapter("opencode");
        let mut session = SessionConfig::new("test", "opencode");
        session.prompt = Some("hello".to_string());

        let cmd = build_command(&adapter, &session);
        assert_eq!(cmd.program, "opencode");
        assert_eq!(cmd.stdin_payload.as_deref(), Some("hello"));
        assert!(cmd.args.is_empty()); // No base args for generic
    }

    // ── build_resume_command tests ───────────────────────────

    #[test]
    fn claude_resume_command() {
        let adapter = claude_config();
        let config = SessionConfig::new("test", "claude");
        let mut state = SessionState::new_for_test("s1".into(), config);
        state.external_session_id = Some("ext-123".to_string());

        let cmd = build_resume_command(&adapter, &state).unwrap();
        assert_eq!(cmd.program, "claude");
        assert!(cmd.args.contains(&"--resume".to_string()));
        assert!(cmd.args.contains(&"ext-123".to_string()));
    }

    #[test]
    fn codex_resume_command() {
        let adapter = codex_config();
        let config = SessionConfig::new("test", "codex");
        let mut state = SessionState::new_for_test("s1".into(), config);
        state.external_session_id = Some("thread-abc".to_string());

        let cmd = build_resume_command(&adapter, &state).unwrap();
        assert_eq!(cmd.program, "codex");
        // Should have: exec resume thread-abc
        assert!(cmd.args.contains(&"exec".to_string()));
        assert!(cmd.args.contains(&"resume".to_string()));
        assert!(cmd.args.contains(&"thread-abc".to_string()));
    }

    #[test]
    fn generic_no_resume() {
        let adapter = generic_fallback_adapter("opencode");
        let config = SessionConfig::new("test", "opencode");
        let mut state = SessionState::new_for_test("s1".into(), config);
        state.external_session_id = Some("ext-123".to_string());

        assert!(build_resume_command(&adapter, &state).is_none());
    }

    // ── parse_line tests ─────────────────────────────────────

    #[test]
    fn claude_parse_progress_line() {
        let adapter = claude_config();
        let line = r#"{"type":"assistant","message":"working..."}"#;
        let event = parse_line(&adapter, line);
        assert!(event.is_some());
        assert!(matches!(
            event.unwrap(),
            SessionDriverEvent::Progress { .. }
        ));
    }

    #[test]
    fn claude_parse_result_line_not_progress() {
        let adapter = claude_config();
        // "result" type is not in progress_types, only in result_type
        let line = r#"{"type":"result","subtype":"success","result":"done"}"#;
        let event = parse_line(&adapter, line);
        assert!(event.is_none());
    }

    #[test]
    fn parse_line_invalid_json() {
        let adapter = claude_config();
        let event = parse_line(&adapter, "not json at all");
        assert!(event.is_none());
    }

    #[test]
    fn parse_line_no_progress_config() {
        let adapter = generic_fallback_adapter("test");
        let line = r#"{"type":"progress"}"#;
        let event = parse_line(&adapter, line);
        assert!(event.is_none());
    }

    // ── parse_final tests ────────────────────────────────────

    #[test]
    fn claude_parse_final_success() {
        let adapter = claude_config();
        let stdout = r#"{"type":"system.init","session_id":"sess-1"}
{"type":"assistant","content":"thinking..."}
{"type":"result","subtype":"success","result":"Login page implemented successfully","total_cost_usd":0.12,"session_id":"sess-1","usage":{"input_tokens":5000,"output_tokens":2000},"num_turns":3,"duration_ms":45000}
"#;
        let (result, ext_id) = parse_final(&adapter, stdout, "", Some(0)).unwrap();

        // Should have extracted session_id
        assert_eq!(ext_id.as_deref(), Some("sess-1"));

        // Check AgentResult fields
        if let Value::Record(ref fields) = result.value {
            // plan
            if let Some(cv) = fields.get("plan") {
                if let Value::Text(ref s) = cv.value {
                    assert_eq!(s, "Login page implemented successfully");
                } else {
                    panic!("plan should be Text");
                }
            }
            // cost_usd
            if let Some(cv) = fields.get("cost_usd") {
                if let Value::Number(n) = cv.value {
                    assert!((n - 0.12).abs() < 0.001);
                }
            }
            // confidence capped at 0.99
            assert!(matches!(result.confidence, Some(c) if c <= 0.99));

            // metadata should have tokens
            if let Some(cv) = fields.get("metadata") {
                if let Value::Record(ref meta) = cv.value {
                    assert!(meta.contains_key("tokens_in"));
                    assert!(meta.contains_key("tokens_out"));
                }
            }
        } else {
            panic!("result should be Record");
        }
    }

    #[test]
    fn claude_parse_final_failure_subtype() {
        let adapter = claude_config();
        let stdout = r#"{"type":"result","subtype":"error","error":"rate limited"}
"#;
        let err = parse_final(&adapter, stdout, "", Some(0)).unwrap_err();
        assert!(err.contains("error"));
    }

    #[test]
    fn parse_final_nonzero_exit() {
        let adapter = claude_config();
        let err = parse_final(&adapter, "", "", Some(1)).unwrap_err();
        assert!(err.contains("exited with code 1"));
    }

    #[test]
    fn text_fallback_parse_final() {
        let adapter = generic_fallback_adapter("test");
        let stdout = "Here is the implementation plan:\n1. Create files\n2. Write tests";
        let (result, ext_id) = parse_final(&adapter, stdout, "", Some(0)).unwrap();

        assert!(ext_id.is_none());
        if let Value::Record(ref fields) = result.value {
            if let Some(cv) = fields.get("plan") {
                if let Value::Text(ref s) = cv.value {
                    assert!(s.contains("implementation plan"));
                }
            }
        }
    }

    #[test]
    fn empty_stdout_parse_final() {
        let adapter = generic_fallback_adapter("test");
        let (result, _) = parse_final(&adapter, "", "", Some(0)).unwrap();
        // Should succeed with default fields
        assert!(matches!(result.value, Value::Record(_)));
    }

    // ── error extraction tests ───────────────────────────────

    #[test]
    fn codex_error_extraction_from_jsonl() {
        // Real Codex output when hitting usage limit
        let stdout = r#"{"type":"thread.started","thread_id":"019d77ba-58b8-7411-be37-5c4e70330777"}
{"type":"turn.started"}
{"type":"error","message":"You've hit your usage limit. Upgrade to Pro."}
{"type":"turn.failed","error":{"message":"You've hit your usage limit. Upgrade to Pro."}}
"#;
        let adapter = codex_config();
        let err = parse_final(&adapter, stdout, "", Some(1)).unwrap_err();
        assert!(
            err.contains("usage limit"),
            "error should contain the actual message, got: {}",
            err
        );
    }

    #[test]
    fn error_extraction_from_stderr() {
        let adapter = generic_fallback_adapter("test");
        let err = parse_final(&adapter, "", "command not found: test", Some(127)).unwrap_err();
        assert!(
            err.contains("command not found"),
            "error should contain stderr, got: {}",
            err
        );
    }

    #[test]
    fn nonzero_exit_with_no_output() {
        let adapter = generic_fallback_adapter("test");
        let err = parse_final(&adapter, "", "", Some(1)).unwrap_err();
        assert!(err.contains("exited with code 1"));
    }

    #[tokio::test]
    async fn reader_panic_fails_output_drain() {
        let (stop_tx, _stop_rx) = watch::channel(false);
        let stdout_task: JoinHandle<String> = tokio::spawn(async { panic!("reader failed") });
        let stderr_task = tokio::spawn(async { "stderr".to_string() });

        let error = drain_output_readers("json-agent", stdout_task, stderr_task, stop_tx)
            .await
            .expect_err("a panicking reader must fail the drain");
        assert!(
            error.starts_with("adapter 'json-agent': reading output failed: "),
            "{error}"
        );
    }

    // ── Process control tests (#763) ─────────────────────────

    #[cfg(unix)]
    const PROCESS_TEST_TIMEOUT: Duration = Duration::from_secs(10);

    #[cfg(unix)]
    fn shell_command(script: impl Into<String>, stdin_payload: Option<String>) -> CliCommand {
        CliCommand {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), script.into()],
            stdin_payload,
            working_dir: None,
        }
    }

    #[cfg(unix)]
    fn json_test_adapter() -> AdapterConfig {
        let content = r#"
[adapter]
name = "json-agent"
command = "sh"
output_format = "json"

[adapter.result_mapping]
plan = "result"
cost_usd = "total_cost_usd"
"#;
        parse_adapter_toml_str(content, Path::new("json/ADAPTER.toml")).unwrap()
    }

    #[cfg(unix)]
    fn shell_adapter(name: &str, script: &str) -> AdapterConfig {
        AdapterConfig {
            name: name.to_string(),
            description: String::new(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            prompt_delivery: PromptDelivery::Stdin,
            output_format: OutputFormat::Text,
            flags: HashMap::new(),
            resume: None,
            permissions: None,
            result_mapping: crate::runtime::adapter_loader::ResultMappingConfig {
                plan: None,
                patch_summary: None,
                files_changed: None,
                cost_usd: None,
                session_id: None,
                confidence_default: 0.5,
                metadata: HashMap::new(),
            },
            progress: None,
            path: std::path::PathBuf::from("test/ADAPTER.toml"),
        }
    }

    #[cfg(unix)]
    fn shell_path(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    async fn wait_for_path(path: &Path) {
        tokio::time::timeout(PROCESS_TEST_TIMEOUT, async {
            while !path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
    }

    #[cfg(unix)]
    fn read_pid(path: &Path) -> i32 {
        std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[cfg(unix)]
    async fn wait_for_pid(path: &Path) -> i32 {
        tokio::time::timeout(PROCESS_TEST_TIMEOUT, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(path) {
                    if let Ok(pid) = text.trim().parse::<i32>() {
                        break pid;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for pid in {}", path.display()))
    }

    #[cfg(unix)]
    fn assert_pid_gone(pid: i32) {
        let result = unsafe { libc::kill(pid, 0) };
        assert_eq!(result, -1, "process {pid} still exists");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH),
            "process {pid} was not reaped"
        );
    }

    #[cfg(unix)]
    async fn wait_pid_gone(pid: i32) {
        tokio::time::timeout(PROCESS_TEST_TIMEOUT, async {
            loop {
                let result = unsafe { libc::kill(pid, 0) };
                if result == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for process {pid} to end"));
    }

    #[cfg(unix)]
    struct KillOnDrop(i32);

    #[cfg(unix)]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.0 > 0 {
                let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
    }

    /// Disarmed by clearing the path.
    #[cfg(unix)]
    struct PidFileGuard(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for PidFileGuard {
        fn drop(&mut self) {
            if let Ok(text) = std::fs::read_to_string(&self.0) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
    }

    #[cfg(unix)]
    async fn with_timeout<F: std::future::Future>(label: &str, future: F) -> F::Output {
        tokio::time::timeout(PROCESS_TEST_TIMEOUT, future)
            .await
            .unwrap_or_else(|_| panic!("timed out: {label}"))
    }

    #[cfg(unix)]
    async fn next_event(
        rx: &mut mpsc::UnboundedReceiver<SessionDriverEvent>,
    ) -> Option<SessionDriverEvent> {
        with_timeout("driver event", rx.recv()).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_kill_ends_agent_that_closed_output_and_ignores_sigint() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let ready_path = dir.path().join("ready");
        let script = format!(
            "trap '' INT\necho $$ > {pid}\nexec 1>&-\nexec 2>&-\ntouch {ready}\nexec sleep 600\n",
            pid = shell_path(&pid_path),
            ready = shell_path(&ready_path),
        );
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        wait_for_path(&ready_path).await;
        let pid = read_pid(&pid_path);
        let mut guard = KillOnDrop(pid);

        with_timeout("force_kill", handle.controller.force_kill())
            .await
            .expect("force_kill should succeed");
        assert_pid_gone(pid);
        guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_kill_kills_grandchild_in_group() {
        let dir = tempfile::tempdir().unwrap();
        let leader_path = dir.path().join("leader.pid");
        let child_path = dir.path().join("child.pid");
        let mut leader_guard = PidFileGuard(leader_path.clone());
        let mut child_guard = PidFileGuard(child_path.clone());
        let script = format!(
            "sleep 600 &\necho $! > {}\necho $$ > {}\nwait\n",
            shell_path(&child_path),
            shell_path(&leader_path),
        );
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        let leader = wait_for_pid(&leader_path).await;
        let grandchild = wait_for_pid(&child_path).await;
        with_timeout("force_kill", handle.controller.force_kill())
            .await
            .expect("force_kill should succeed");
        assert_pid_gone(leader);
        wait_pid_gone(grandchild).await;
        assert_pid_gone(grandchild);
        leader_guard.0 = Default::default();
        child_guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_handle_kills_grandchild_in_group() {
        let dir = tempfile::tempdir().unwrap();
        let leader_path = dir.path().join("leader.pid");
        let child_path = dir.path().join("child.pid");
        let mut leader_guard = PidFileGuard(leader_path.clone());
        let mut child_guard = PidFileGuard(child_path.clone());
        let script = format!(
            "sleep 600 &\necho $! > {}\necho $$ > {}\nwait\n",
            shell_path(&child_path),
            shell_path(&leader_path),
        );
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        let leader = wait_for_pid(&leader_path).await;
        let grandchild = wait_for_pid(&child_path).await;
        drop(handle);
        wait_pid_gone(leader).await;
        wait_pid_gone(grandchild).await;
        assert_pid_gone(leader);
        assert_pid_gone(grandchild);
        leader_guard.0 = Default::default();
        child_guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_cancel_escalation_kills_grandchild_in_group() {
        use crate::runtime::session_manager::{default_session_dir, SessionManager, SessionStatus};

        let dir = tempfile::tempdir().unwrap();
        let leader_path = dir.path().join("leader.pid");
        let child_path = dir.path().join("child.pid");
        let mut leader_guard = PidFileGuard(leader_path.clone());
        let mut child_guard = PidFileGuard(child_path.clone());
        let script = format!(
            "trap '' INT TERM\nsleep 600 &\necho $! > {}\necho $$ > {}\nwait\n",
            shell_path(&child_path),
            shell_path(&leader_path),
        );
        let manager = SessionManager::new(default_session_dir(dir.path()));
        manager.register_driver(
            "slow",
            Arc::new(ConfigDrivenDriver::new(shell_adapter("slow", &script))),
        );
        let mut config = SessionConfig::new("s", "slow");
        config.cancel_timeout_secs = 0;

        let id = with_timeout("spawn", manager.spawn(config))
            .await
            .expect("session spawn");
        let leader = wait_for_pid(&leader_path).await;
        let grandchild = wait_for_pid(&child_path).await;
        manager.cancel(&id).unwrap();
        let state = with_timeout("session wait", manager.wait(&id))
            .await
            .expect("session wait");
        assert_eq!(state.status, SessionStatus::Cancelled);
        wait_pid_gone(leader).await;
        wait_pid_gone(grandchild).await;
        assert_pid_gone(leader);
        assert_pid_gone(grandchild);
        leader_guard.0 = Default::default();
        child_guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_is_seen_while_descendant_holds_stdout_open() {
        let dir = tempfile::tempdir().unwrap();
        let descendant_pid_path = dir.path().join("descendant.pid");
        let script = format!(
            "sleep 600 &\necho $! > {}\necho done\nexit 0\n",
            shell_path(&descendant_pid_path),
        );
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        match next_event(&mut handle.events).await {
            Some(SessionDriverEvent::Completed { result }) => {
                if let Value::Record(fields) = result.value {
                    match fields.get("plan") {
                        Some(cv) => {
                            assert!(matches!(&cv.value, Value::Text(s) if s.as_str() == "done"))
                        }
                        None => panic!("missing plan field"),
                    }
                } else {
                    panic!("expected record result");
                }
            }
            _ => panic!("expected Completed event while descendant holds stdout"),
        }

        let descendant_pid = read_pid(&descendant_pid_path);
        let _guard = KillOnDrop(descendant_pid);
        assert_eq!(
            unsafe { libc::kill(descendant_pid, 0) },
            0,
            "descendant should still be alive and holding stdout open"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn killed_process_reports_cost_then_signal_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ready_path = dir.path().join("ready");
        let script = format!(
            r#"printf '%s\n' '{{"result":"ok","total_cost_usd":0.42}}'
touch {}
exec sleep 600
"#,
            shell_path(&ready_path),
        );
        let driver = ConfigDrivenDriver::new(json_test_adapter());
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        wait_for_path(&ready_path).await;
        with_timeout("force_kill", handle.controller.force_kill())
            .await
            .expect("force_kill should succeed");

        match next_event(&mut handle.events).await {
            Some(SessionDriverEvent::TotalCost { total_usd }) => {
                assert!((total_usd - 0.42).abs() < 1e-6);
            }
            _ => panic!("expected TotalCost first"),
        }
        match next_event(&mut handle.events).await {
            Some(SessionDriverEvent::Failed { error }) => {
                assert!(
                    error.contains("json-agent"),
                    "error should name the adapter: {error}"
                );
                assert!(
                    error.contains(&libc::SIGKILL.to_string()),
                    "error should name the signal number: {error}"
                );
            }
            _ => panic!("expected Failed second"),
        }
        assert!(
            next_event(&mut handle.events).await.is_none(),
            "killed process must not complete"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_and_kill_after_end_return_ok() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let script = format!("echo $$ > {}\nexit 0\n", shell_path(&pid_path));
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        assert!(matches!(
            next_event(&mut handle.events).await,
            Some(SessionDriverEvent::Completed { .. })
        ));
        let pid = read_pid(&pid_path);
        assert_pid_gone(pid);

        with_timeout(
            "request_cancel after end",
            handle.controller.request_cancel(),
        )
        .await
        .expect("cancel after end should return Ok");
        with_timeout("force_kill after end", handle.controller.force_kill())
            .await
            .expect("kill after end should return Ok");
        assert_pid_gone(pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_force_kill_calls_share_the_exit() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let ready_path = dir.path().join("ready");
        let script = format!(
            "trap '' INT\necho $$ > {}\nexec 1>&-\nexec 2>&-\ntouch {}\nexec sleep 600\n",
            shell_path(&pid_path),
            shell_path(&ready_path),
        );
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        wait_for_path(&ready_path).await;
        let pid = read_pid(&pid_path);
        let mut guard = KillOnDrop(pid);

        let (first, second) = with_timeout("concurrent force_kill", async {
            tokio::join!(
                handle.controller.force_kill(),
                handle.controller.force_kill()
            )
        })
        .await;
        assert!(first.is_ok(), "first force_kill failed: {first:?}");
        assert!(second.is_ok(), "second force_kill failed: {second:?}");
        assert_pid_gone(pid);
        guard.0 = Default::default();

        with_timeout("repeated force_kill", handle.controller.force_kill())
            .await
            .expect("repeated force_kill after exit should return Ok");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_stderr_before_stdout_does_not_deadlock() {
        let script = "yes x | head -c 262144 >&2\necho done\n";
        let driver = ConfigDrivenDriver::new(generic_fallback_adapter("test-agent"));
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        match next_event(&mut handle.events).await {
            Some(SessionDriverEvent::Completed { result }) => {
                if let Value::Record(fields) = result.value {
                    assert!(fields.contains_key("plan"));
                } else {
                    panic!("expected record result");
                }
            }
            _ => panic!("expected Completed after large stderr"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_json_result_is_not_lost_after_exit() {
        let script = r#"printf '{"result":"'
head -c 262144 /dev/zero | tr '\000' x
printf '","total_cost_usd":0.42}\n'
"#;
        for _ in 0..8 {
            let driver = ConfigDrivenDriver::new(json_test_adapter());
            let mut handle = driver
                .spawn_process(shell_command(script, None))
                .await
                .unwrap();

            match next_event(&mut handle.events).await {
                Some(SessionDriverEvent::Completed { result }) => {
                    let Value::Record(fields) = result.value else {
                        panic!("expected record result");
                    };
                    let Some(cv) = fields.get("plan") else {
                        panic!("missing plan field");
                    };
                    let Value::Text(plan) = &cv.value else {
                        panic!("expected text plan");
                    };
                    assert_eq!(plan.len(), 262144, "large result was truncated");
                    assert!(
                        plan.bytes().all(|b| b == b'x'),
                        "large result content changed"
                    );
                }
                _ => panic!("expected Completed for large JSON result"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_utf8_progress_line_then_valid_result_completes() {
        let script = r#"printf '{"type":"assistant","message":"bad\377"}\n'
printf '{"type":"result","subtype":"success","result":"ok"}\n'
"#;
        let driver = ConfigDrivenDriver::new(claude_config());
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();

        let mut saw_progress = false;
        loop {
            match next_event(&mut handle.events).await {
                Some(SessionDriverEvent::Progress { .. }) => saw_progress = true,
                Some(SessionDriverEvent::Completed { result }) => {
                    let Value::Record(fields) = result.value else {
                        panic!("expected record result");
                    };
                    let Some(cv) = fields.get("plan") else {
                        panic!("missing plan field");
                    };
                    assert!(matches!(&cv.value, Value::Text(s) if s.as_str() == "ok"));
                    break;
                }
                Some(SessionDriverEvent::Failed { error }) => {
                    panic!("expected completion, got failure: {error}")
                }
                _ => panic!("expected progress and completion"),
            }
        }
        assert!(saw_progress, "invalid UTF-8 progress line was dropped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn flooded_stdout_with_newlines_completes_with_result() {
        let dir = tempfile::tempdir().unwrap();
        let writer_pid_path = dir.path().join("writer.pid");
        let script = format!(
            r#"yes &
echo $! > {}
printf '{{"type":"result","subtype":"success","result":"ok"}}\n'
exit 0
"#,
            shell_path(&writer_pid_path),
        );
        let driver = ConfigDrivenDriver::new(claude_config());
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();
        let writer_pid = wait_for_pid(&writer_pid_path).await;
        let mut guard = KillOnDrop(writer_pid);

        let result = with_timeout("flooded session", async {
            loop {
                match next_event(&mut handle.events).await {
                    Some(SessionDriverEvent::Completed { result }) => break result,
                    Some(SessionDriverEvent::Failed { error }) => {
                        panic!("flooded session failed: {error}")
                    }
                    Some(_) => {}
                    None => panic!("event stream closed before completion"),
                }
            }
        })
        .await;
        let _ = unsafe { libc::kill(writer_pid, libc::SIGKILL) };
        wait_pid_gone(writer_pid).await;
        guard.0 = Default::default();

        let Value::Record(fields) = result.value else {
            panic!("expected record result");
        };
        let Some(cv) = fields.get("plan") else {
            panic!("missing plan field");
        };
        assert!(matches!(&cv.value, Value::Text(s) if s.as_str() == "ok"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn flooded_stdout_without_newlines_completes() {
        let dir = tempfile::tempdir().unwrap();
        let writer_pid_path = dir.path().join("writer.pid");
        let script = format!(
            r#"tr -d '\n' < /dev/zero &
echo $! > {}
printf '{{"type":"result","subtype":"success","result":"ok"}}\n'
exit 0
"#,
            shell_path(&writer_pid_path),
        );
        let driver = ConfigDrivenDriver::new(claude_config());
        let mut handle = driver
            .spawn_process(shell_command(script, None))
            .await
            .unwrap();
        let writer_pid = wait_for_pid(&writer_pid_path).await;
        let mut guard = KillOnDrop(writer_pid);

        let event = with_timeout("flooded session", next_event(&mut handle.events)).await;
        let _ = unsafe { libc::kill(writer_pid, libc::SIGKILL) };
        wait_pid_gone(writer_pid).await;
        guard.0 = Default::default();

        match event {
            Some(SessionDriverEvent::Completed { .. }) => {}
            Some(SessionDriverEvent::Failed { error }) => {
                panic!("flooded session failed: {error}")
            }
            _ => panic!("expected completion for flooded session"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_prompt_does_not_block_start_and_force_kill_ends_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut guard = PidFileGuard(pid_path.clone());
        let script = format!("echo $$ > {}\nexec sleep 600\n", shell_path(&pid_path),);
        let driver = Arc::new(ConfigDrivenDriver::new(generic_fallback_adapter(
            "test-agent",
        )));
        let payload = "x".repeat(4 * 1024 * 1024);
        let spawn_task = tokio::spawn({
            let driver = driver.clone();
            async move {
                driver
                    .spawn_process(shell_command(script, Some(payload)))
                    .await
            }
        });

        let pid = wait_for_pid(&pid_path).await;
        let handle = with_timeout("spawn_process", async {
            spawn_task.await.expect("spawn task panicked")
        })
        .await
        .expect("spawn_process with a large prompt must return");

        with_timeout("force_kill", handle.controller.force_kill())
            .await
            .expect("force_kill should succeed");
        assert_pid_gone(pid);
        guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_handle_while_writing_large_prompt_ends_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut guard = PidFileGuard(pid_path.clone());
        let script = format!("echo $$ > {}\nexec sleep 600\n", shell_path(&pid_path));
        let driver = Arc::new(ConfigDrivenDriver::new(generic_fallback_adapter(
            "test-agent",
        )));
        let payload = "x".repeat(4 * 1024 * 1024);
        let spawn_task = tokio::spawn({
            let driver = driver.clone();
            async move {
                driver
                    .spawn_process(shell_command(script, Some(payload)))
                    .await
            }
        });

        let pid = wait_for_pid(&pid_path).await;
        let handle = with_timeout("spawn_process", async {
            spawn_task.await.expect("spawn task panicked")
        })
        .await
        .expect("spawn_process with a large prompt must return");

        drop(handle);
        wait_pid_gone(pid).await;
        guard.0 = Default::default();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_with_large_prompt_and_timeout_ends_cancelled() {
        use crate::runtime::session_manager::{
            default_session_dir, SessionConfig, SessionManager, SessionStatus,
        };

        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut guard = PidFileGuard(pid_path.clone());
        let script = format!("echo $$ > {}\nexec sleep 600\n", shell_path(&pid_path));
        let manager = SessionManager::new(default_session_dir(dir.path()));
        manager.register_driver(
            "slow",
            Arc::new(ConfigDrivenDriver::new(shell_adapter("slow", &script))),
        );
        let mut config = SessionConfig::new("s", "slow");
        config.prompt = Some("x".repeat(4 * 1024 * 1024));
        config.timeout_secs = Some(1);
        config.cancel_timeout_secs = 0;

        let spawn_task = tokio::spawn({
            let manager = manager.clone();
            async move { manager.spawn(config).await }
        });
        let pid = wait_for_pid(&pid_path).await;
        let id = with_timeout("spawn", async {
            spawn_task.await.expect("spawn task panicked")
        })
        .await
        .expect("session spawn with a large prompt must return");
        let state = with_timeout("session wait", manager.wait(&id))
            .await
            .expect("session wait failed");
        assert_eq!(state.status, SessionStatus::Cancelled);
        assert_eq!(state.error.as_deref(), Some("session timed out after 1s"));
        assert_pid_gone(pid);
        guard.0 = Default::default();
    }
}
