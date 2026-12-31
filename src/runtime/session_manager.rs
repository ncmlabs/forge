// FORGE session manager — session runtime lifecycle (issue #190)
//
// Manages long-running external agent sessions with stable UUIDs,
// persisted state, resumable startup recovery, budget tracking,
// progress listeners, and graceful cancellation escalation.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};
use uuid::Uuid;

use crate::llm::cost_tracker::{BudgetError, CostTracker};
use crate::runtime::agent::AgentSignal;
use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::event_bus::{EventPayload, SharedEventBus};
use crate::runtime::task_owner::RunOwner;
use crate::runtime::verification::{ContradictionSeverity, VerificationResult};
use crate::tracer::{AgentIdentity, Tracer};

pub type SessionId = String;
pub type ListenerId = String;
pub type SharedSessionManager = Arc<SessionManager>;
pub type SessionListener = Arc<dyn Fn(SessionEvent) + Send + Sync>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum SessionRunError {
    #[error("{0}")]
    Budget(#[from] BudgetError),
    #[error("{0}")]
    Other(String),
}

impl From<String> for SessionRunError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

/// The run-bound resources a session charges and reports through (#617).
/// Stored on the session entry, never on `SessionState` or the manager, so
/// executors that share a manager charge their own runs.
#[derive(Clone, Default)]
pub struct SessionRunContext {
    pub owner: Option<AgentIdentity>,
    pub tracker: Option<CostTracker>,
    pub tracer: Option<Tracer>,
    pub run_owner: Option<RunOwner>,
}

impl SessionRunContext {
    pub fn new(
        owner: Option<AgentIdentity>,
        tracker: Option<CostTracker>,
        tracer: Option<Tracer>,
        run_owner: Option<RunOwner>,
    ) -> Self {
        Self {
            owner,
            tracker,
            tracer,
            run_owner,
        }
    }

    pub fn with_owner(owner: Option<AgentIdentity>) -> Self {
        Self {
            owner,
            ..Self::default()
        }
    }

    pub fn with_tracker(tracker: Option<CostTracker>) -> Self {
        Self {
            tracker,
            ..Self::default()
        }
    }

    fn cost_tracer(&self) -> Option<Tracer> {
        let tracer = self.tracer.clone()?;
        Some(match &self.owner {
            Some(owner) => tracer.scoped(owner.clone()),
            None => tracer,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SessionStatus {
    Starting,
    Running,
    Completing,
    Done,
    Failed,
    Cancelled,
}

impl SessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionStatus::Starting => "starting",
            SessionStatus::Running => "running",
            SessionStatus::Completing => "completing",
            SessionStatus::Done => "done",
            SessionStatus::Failed => "failed",
            SessionStatus::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            SessionStatus::Done | SessionStatus::Failed | SessionStatus::Cancelled
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfig {
    pub name: String,
    pub agent: String,
    pub prompt: Option<String>,
    pub tools: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub budget_usd: Option<f32>,
    pub gives: Option<String>,
    pub cancel_timeout_secs: u64,
    /// Working directory for sandbox isolation (issue #194).
    #[serde(default)]
    pub working_dir: Option<String>,
}

impl SessionConfig {
    pub fn new(name: impl Into<String>, agent: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            agent: agent.into(),
            prompt: None,
            tools: Vec::new(),
            timeout_secs: None,
            budget_usd: None,
            gives: None,
            cancel_timeout_secs: 5,
            working_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionProgress {
    pub ts: DateTime<Utc>,
    pub payload: ConfidentValue,
    pub cost_delta_usd: f32,
}

/// Lightweight summary of verification contradictions for quick session-level
/// access without parsing the full AgentResult metadata (issue #205).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContradictionSummary {
    pub count: usize,
    pub high_severity_count: usize,
    pub max_severity: String,
    pub verification_status: String,
    pub risk_class: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub id: SessionId,
    pub config: SessionConfig,
    pub status: SessionStatus,
    pub external_session_id: Option<String>,
    pub process_id: Option<u32>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub cost_usd: f32,
    pub budget_exceeded: bool,
    pub latest_progress: Option<ConfidentValue>,
    pub progress_events: Vec<SessionProgress>,
    pub output: Option<ConfidentValue>,
    pub error: Option<String>,
    /// Contradiction summary from verification (issue #205).
    /// Persisted for quick resume-time access without parsing full metadata.
    #[serde(default)]
    pub contradiction_summary: Option<ContradictionSummary>,
}

impl SessionState {
    fn new(id: SessionId, config: SessionConfig) -> Self {
        let now = Utc::now();
        Self {
            id,
            config,
            status: SessionStatus::Starting,
            external_session_id: None,
            process_id: None,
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

    /// Test-only constructor for building SessionState in adapter tests.
    #[cfg(test)]
    pub fn new_for_test(id: SessionId, config: SessionConfig) -> Self {
        Self::new(id, config)
    }
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Spawned {
        session_id: SessionId,
    },
    StateChanged {
        session_id: SessionId,
        status: SessionStatus,
    },
    Progress {
        session_id: SessionId,
        payload: ConfidentValue,
        timestamp: DateTime<Utc>,
        message: Option<String>,
    },
    BudgetUpdated {
        session_id: SessionId,
        total_cost_usd: f32,
    },
    Completed {
        session_id: SessionId,
        result: ConfidentValue,
        duration_secs: f64,
        final_status: SessionStatus,
    },
    Failed {
        session_id: SessionId,
        error: String,
    },
    Cancelled {
        session_id: SessionId,
    },
    ResumeAttempted {
        session_id: SessionId,
    },
    ResumeFailed {
        session_id: SessionId,
        error: String,
    },
    /// Emitted when verification detects contradictions in a completed session (issue #205).
    ContradictionDetected {
        session_id: SessionId,
        contradiction_count: usize,
        high_severity_count: usize,
        max_severity: String,
        verification_status: String,
        risk_class: String,
    },
}

#[derive(Clone)]
pub enum SessionDriverEvent {
    Progress {
        payload: ConfidentValue,
        cost_delta_usd: f32,
    },
    Cost {
        delta_usd: f32,
    },
    /// The session's reported total cost, sent when a failed result still
    /// carries its authoritative total (#617).
    TotalCost {
        total_usd: f64,
    },
    Completing,
    Completed {
        result: ConfidentValue,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

pub struct SessionRuntimeHandle {
    pub external_session_id: Option<String>,
    pub process_id: Option<u32>,
    pub events: mpsc::UnboundedReceiver<SessionDriverEvent>,
    pub controller: Arc<dyn SessionController>,
}

#[async_trait]
pub trait SessionController: Send + Sync {
    async fn request_cancel(&self) -> Result<(), String>;
    async fn force_kill(&self) -> Result<(), String>;
}

pub struct NoopSessionController;

#[async_trait]
impl SessionController for NoopSessionController {
    async fn request_cancel(&self) -> Result<(), String> {
        Ok(())
    }

    async fn force_kill(&self) -> Result<(), String> {
        Ok(())
    }
}

#[async_trait]
pub trait SessionDriver: Send + Sync {
    async fn start(
        &self,
        session_id: &str,
        config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String>;

    async fn resume(&self, state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String>;
}

struct LiveSession {
    controller: Arc<dyn SessionController>,
}

/// Why a session was stopped (#763). Recorded once, under the entry lock,
/// before any cancellation task is spawned; not persisted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReason {
    Cancel,
    Budget,
    Timeout,
}

impl StopReason {
    fn is_forced(self) -> bool {
        !matches!(self, Self::Cancel)
    }
}

struct SessionEntry {
    state: SessionState,
    local_listeners: Vec<SessionListener>,
    live: Option<LiveSession>,
    notify: Arc<Notify>,
    /// Run-bound resources this session charges and reports through (#617,
    /// #679): owner identity, cost tracker, caller tracer and run owner.
    context: SessionRunContext,
    /// The run-budget error this session hit, if any (#617). Remembered on the
    /// entry (not `SessionState`) so completion and cancellation agree.
    budget_error: Option<BudgetError>,
    /// The first accepted stop (#763): cancel, budget or timeout.
    stop: Option<StopReason>,
    /// Whether a cancel task is currently running for this stop (#763).
    stop_task_active: bool,
    /// Whether the stop escalated from graceful cancel to a kill attempt
    /// (#763). Once set, a reported success is no longer within grace.
    stop_escalated: bool,
    /// Storage error from a failed attach whose kill also failed (#763).
    /// Whatever ends the session later stays `Failed` with this error.
    attach_error: Option<String>,
}

impl SessionEntry {
    fn stop_message(&self) -> Option<String> {
        match self.stop {
            Some(StopReason::Timeout) => self
                .state
                .config
                .timeout_secs
                .map(|secs| format!("session timed out after {}s", secs))
                .or_else(|| self.state.error.clone()),
            Some(StopReason::Budget) => self
                .budget_error
                .as_ref()
                .map(|error| error.to_string())
                .or_else(|| session_budget_error(&self.state))
                .or_else(|| self.state.error.clone()),
            _ => None,
        }
    }

    /// Decide and apply an ending without output under the entry lock (#763):
    /// attach error first, then an accepted stop, then `fallback`.
    fn finish_ending(&mut self, fallback: Ending) -> (bool, SessionState, Arc<Notify>) {
        let failed = if let Some(error) = self.attach_error.clone() {
            self.state.error = Some(error);
            true
        } else if let Some(reason) = self.stop {
            if reason.is_forced() {
                if let Some(message) = self.stop_message() {
                    self.state.error = Some(message);
                }
            } else {
                self.state.error = fallback.error();
            }
            false
        } else {
            match fallback {
                Ending::Failed(error) => {
                    self.state.error = Some(error);
                    true
                }
                Ending::Cancelled(error) => {
                    self.state.error = error;
                    false
                }
            }
        };
        self.state.status = if failed {
            SessionStatus::Failed
        } else {
            SessionStatus::Cancelled
        };
        self.state.updated_at = Utc::now();
        let notify = self.notify.clone();
        self.live = None;
        (failed, self.state.clone(), notify)
    }
}

enum SessionCostUpdate {
    Delta(f32),
    FinalTotal(f64),
}

/// How a session without output ends unless a stop or attach error wins.
enum Ending {
    Failed(String),
    Cancelled(Option<String>),
}

impl Ending {
    fn error(self) -> Option<String> {
        match self {
            Self::Failed(error) => Some(error),
            Self::Cancelled(error) => error,
        }
    }
}

/// A session's own budget error when its cost exceeds its `budget`.
fn session_budget_error(state: &SessionState) -> Option<String> {
    let budget = state.config.budget_usd?;
    (state.cost_usd > budget).then(|| {
        format!(
            "session budget exceeded: spent ${:.4} of ${:.4}",
            state.cost_usd, budget
        )
    })
}

/// Ensures a run whose budget was used up still cancels its live session even
/// if the run ends before the event task's watch can run (#617). Dropping the
/// guard (owner seal abort or stream end) performs the cancel synchronously.
struct BudgetCancelGuard {
    manager: SessionManager,
    session_id: SessionId,
    tracker: CostTracker,
}

impl Drop for BudgetCancelGuard {
    fn drop(&mut self) {
        if self.tracker.is_latched_exhausted() {
            let error = self.tracker.budget_error();
            self.manager
                .apply_run_budget_exceeded(&self.session_id, error);
        }
    }
}

struct SessionManagerInner {
    sessions: HashMap<SessionId, SessionEntry>,
    listeners: HashMap<ListenerId, SessionListener>,
    drivers: HashMap<String, Arc<dyn SessionDriver>>,
    /// Set by `stop_for_exit` (#763): new sessions are refused, entries are
    /// removed so state and file writes stop, and late handles are killed.
    /// Traces and events published after the stop are harmless.
    stopping_for_exit: bool,
}

/// Process-wide list of live managers (#803): weak references so an unused
/// manager is never kept alive, and the exit stop flag so a manager created
/// after the stop begins refuses new sessions too.
struct SessionManagerList {
    managers: Vec<(PathBuf, Weak<Mutex<SessionManagerInner>>)>,
    stopping: bool,
}

impl SessionManagerList {
    fn new() -> Self {
        Self {
            managers: Vec::new(),
            stopping: false,
        }
    }

    fn enter(&mut self, base_dir: PathBuf, inner: &Arc<Mutex<SessionManagerInner>>) {
        self.managers
            .retain(|(_, manager)| manager.strong_count() > 0);
        self.managers.push((base_dir, Arc::downgrade(inner)));
    }

    fn begin_stop(&mut self) -> Vec<(PathBuf, Arc<Mutex<SessionManagerInner>>)> {
        self.stopping = true;
        self.managers
            .drain(..)
            .filter_map(|(base_dir, manager)| manager.upgrade().map(|inner| (base_dir, inner)))
            .collect()
    }
}

static SESSION_MANAGERS: LazyLock<Arc<Mutex<SessionManagerList>>> =
    LazyLock::new(|| Arc::new(Mutex::new(SessionManagerList::new())));

/// A set of session managers one program stop ends (#643). The global set
/// holds every manager in the process (#803); a test can own a private set.
#[derive(Clone)]
pub struct SessionStop {
    list: Arc<Mutex<SessionManagerList>>,
}

impl SessionStop {
    pub fn global() -> Self {
        Self {
            list: SESSION_MANAGERS.clone(),
        }
    }

    pub fn new() -> Self {
        Self {
            list: Arc::new(Mutex::new(SessionManagerList::new())),
        }
    }

    /// Stop every manager in this set within `within`, state writes included.
    pub async fn stop(&self, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        let managers = {
            let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
            list.begin_stop()
        };
        let mut stops = tokio::task::JoinSet::new();
        for (base_dir, inner) in managers {
            stops.spawn(SessionManager::stop_inner(base_dir, inner, deadline));
        }
        let mut clean = true;
        while let Some(joined) = stops.join_next().await {
            match joined {
                Ok(ok) => clean &= ok,
                Err(error) => {
                    eprintln!("session manager stop failed: {}", error);
                    clean = false;
                }
            }
        }
        clean
    }
}

impl Default for SessionStop {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct SessionManager {
    base_dir: PathBuf,
    tracer: Option<Tracer>,
    event_bus: Arc<Mutex<Option<SharedEventBus>>>,
    /// Warden signal channel for reporting contradiction failures (issue #205).
    warden_signal_tx: Arc<Mutex<Option<mpsc::Sender<AgentSignal>>>>,
    polling_cancel: Arc<AtomicBool>,
    inner: Arc<Mutex<SessionManagerInner>>,
    verification_engine: Option<Arc<crate::runtime::verification_engine::VerificationEngine>>,
}

impl SessionManager {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self::new_in_list(base_dir, &SESSION_MANAGERS)
    }

    fn new_in_list(base_dir: impl Into<PathBuf>, managers: &Mutex<SessionManagerList>) -> Self {
        let base_dir = base_dir.into();
        let _ = fs::create_dir_all(&base_dir);
        let inner = Arc::new(Mutex::new(SessionManagerInner {
            sessions: HashMap::new(),
            listeners: HashMap::new(),
            drivers: HashMap::new(),
            stopping_for_exit: false,
        }));
        {
            let mut managers = managers.lock().unwrap_or_else(|e| e.into_inner());
            if managers.stopping {
                inner.lock().unwrap().stopping_for_exit = true;
            }
            managers.enter(base_dir.clone(), &inner);
        }
        Self {
            base_dir,
            tracer: None,
            event_bus: Arc::new(Mutex::new(None)),
            warden_signal_tx: Arc::new(Mutex::new(None)),
            polling_cancel: Arc::new(AtomicBool::new(false)),
            inner,
            verification_engine: None,
        }
    }

    pub fn with_tracer(mut self, tracer: Option<Tracer>) -> Self {
        self.tracer = tracer;
        self
    }

    pub fn with_event_bus(self, bus: SharedEventBus) -> Self {
        *self.event_bus.lock().unwrap() = Some(bus);
        self
    }

    pub fn with_verification_engine(
        mut self,
        engine: crate::runtime::verification_engine::VerificationEngine,
    ) -> Self {
        self.verification_engine = Some(Arc::new(engine));
        self
    }

    /// Set the event bus on an already-constructed (possibly Arc'd) manager.
    pub fn set_event_bus(&self, bus: SharedEventBus) {
        *self.event_bus.lock().unwrap() = Some(bus);
    }

    /// Set the warden signal channel for reporting contradiction failures (issue #205).
    pub fn set_warden_signal(&self, tx: mpsc::Sender<AgentSignal>) {
        *self.warden_signal_tx.lock().unwrap() = Some(tx);
    }

    /// Start polling active sessions at the given interval, publishing
    /// `session.poll` events to the EventBus for each non-terminal session.
    /// Default interval: 5 seconds.
    pub fn start_polling(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        self.polling_cancel.store(false, Ordering::SeqCst);
        let cancel = self.polling_cancel.clone();
        let inner = self.inner.clone();
        let event_bus = self.event_bus.clone();
        let tracer = self.tracer.clone();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // skip immediate first tick
            loop {
                ticker.tick().await;
                if cancel.load(Ordering::SeqCst) {
                    break;
                }

                let bus = event_bus.lock().unwrap().clone();
                let Some(bus) = bus else {
                    continue;
                };

                let active_sessions: Vec<SessionState> = {
                    let guard = inner.lock().unwrap();
                    guard
                        .sessions
                        .values()
                        .filter(|e| !e.state.status.is_terminal())
                        .map(|e| e.state.clone())
                        .collect()
                };

                if let Some(ref t) = tracer {
                    t.event_emit("session_manager", "session.poll", active_sessions.len());
                }

                let text = |s: &str| ConfidentValue::deterministic(Value::Text(s.to_string()));
                let num = |n: f64| ConfidentValue::deterministic(Value::Number(n));

                for state in &active_sessions {
                    let mut fields = HashMap::new();
                    fields.insert("session_id".to_string(), text(&state.id));
                    fields.insert("status".to_string(), text(state.status.as_str()));
                    fields.insert("cost_usd".to_string(), num(state.cost_usd as f64));
                    fields.insert(
                        "updated_at".to_string(),
                        text(&state.updated_at.to_rfc3339()),
                    );

                    let payload = EventPayload {
                        event_name: "session.poll".to_string(),
                        args: vec![text(&state.id)],
                        source_agent: "session_manager".to_string(),
                        fields,
                    };

                    if let Ok(bus_guard) = bus.try_read() {
                        bus_guard.publish(&payload);
                    }
                }
            }
        })
    }

    /// Stop the polling task.
    pub fn stop_polling(&self) {
        self.polling_cancel.store(true, Ordering::SeqCst);
    }

    pub fn register_driver(&self, name: impl Into<String>, driver: Arc<dyn SessionDriver>) {
        self.inner
            .lock()
            .unwrap()
            .drivers
            .insert(name.into(), driver);
    }

    pub fn add_listener(&self, listener: SessionListener) -> ListenerId {
        let id = Uuid::new_v4().to_string();
        self.inner
            .lock()
            .unwrap()
            .listeners
            .insert(id.clone(), listener);
        id
    }

    pub fn remove_listener(&self, id: &str) {
        self.inner.lock().unwrap().listeners.remove(id);
    }

    fn stopping_for_exit(&self) -> bool {
        self.inner.lock().unwrap().stopping_for_exit
    }

    /// Stop live agent processes before the process exits (#763).
    ///
    /// From here on new sessions are refused, entries are gone so driver
    /// events change neither state nor file, and a handle arriving for a
    /// session still in `start`/`resume` is killed. Terminal entries are
    /// persisted, and a session with an accepted stop records `cancelled`
    /// unless its process could not be killed; other stored state stays as it
    /// was and worktrees stay.
    pub async fn stop_for_exit(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let _ = Self::stop_inner(self.base_dir.clone(), self.inner.clone(), deadline).await;
    }

    async fn stop_inner(
        base_dir: PathBuf,
        inner: Arc<Mutex<SessionManagerInner>>,
        deadline: tokio::time::Instant,
    ) -> bool {
        let mut entries = {
            let mut guard = inner.lock().unwrap();
            guard.stopping_for_exit = true;
            std::mem::take(&mut guard.sessions)
        };

        let mut kills = tokio::task::JoinSet::new();
        let mut failed_kills: HashSet<SessionId> = HashSet::new();
        for (session_id, entry) in entries.iter_mut() {
            if let Some(live) = entry.live.take() {
                let session_id = session_id.clone();
                failed_kills.insert(session_id.clone());
                kills.spawn(async move {
                    let result = tokio::select! {
                        biased;
                        result = live.controller.force_kill() => result,
                        _ = tokio::time::sleep_until(deadline) => Err("timed out".to_string()),
                    };
                    (session_id, result)
                });
            }
        }

        // A terminal state does not depend on the kill: write it before waiting
        // so a hanging kill cannot keep it out of the stop limit.
        for entry in entries.values() {
            if entry.state.status.is_terminal() {
                let _ = write_state(&base_dir, &entry.state);
            }
        }

        let mut clean = true;
        while let Some(joined) = kills.join_next().await {
            match joined {
                Ok((session_id, result)) => match result {
                    Ok(()) => {
                        failed_kills.remove(&session_id);
                    }
                    Err(error) => {
                        clean = false;
                        eprintln!("session {}: force kill failed: {}", session_id, error);
                    }
                },
                Err(error) => {
                    clean = false;
                    eprintln!("session force kill failed: {}", error);
                }
            }
        }

        let _inner = inner.lock().unwrap();
        for (session_id, mut entry) in entries {
            if !entry.state.status.is_terminal()
                && entry.stop.is_some()
                && !failed_kills.contains(&session_id)
            {
                let snapshot = entry.finish_ending(Ending::Cancelled(None)).1;
                let _ = write_state(&base_dir, &snapshot);
            }
        }
        clean
    }

    pub async fn spawn(&self, config: SessionConfig) -> Result<SessionId, String> {
        self.spawn_with_listeners(config, Vec::new(), SessionRunContext::default())
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn run_to_completion(
        &self,
        config: SessionConfig,
        local_listeners: Vec<SessionListener>,
    ) -> Result<SessionState, String> {
        self.run_to_completion_owned(config, local_listeners, SessionRunContext::default())
            .await
            .map_err(|e| e.to_string())
    }

    /// Admission: attach the caller's tracer and refuse when the shared run
    /// budget is exhausted, before any worktree, storage or driver start
    /// (#617). A session's price is unknown, so a zero limit refuses every
    /// session. No caller tracer means no attach — never the manager's tracer.
    pub fn admit(context: &SessionRunContext) -> Result<(), SessionRunError> {
        let Some(ref tracker) = context.tracker else {
            return Ok(());
        };
        if let Some(ref tracer) = context.tracer {
            tracker.attach_tracer(tracer.clone());
        }
        tracker.check_exhausted().map_err(SessionRunError::Budget)
    }

    /// Run a session on behalf of the caller's run context: the owner identity
    /// names the warden origin (#679), and the tracker, tracer and run owner
    /// charge and cancel this run's work (#617). Neither lives on the manager,
    /// so executors sharing it charge their own runs.
    ///
    /// Only a session that ended `done` succeeds. Any other terminal state
    /// returns its stored error, or `session cancelled` when it has none; the
    /// run budget stays a separate, uncatchable error (#617, #775).
    pub async fn run_to_completion_owned(
        &self,
        config: SessionConfig,
        local_listeners: Vec<SessionListener>,
        context: SessionRunContext,
    ) -> Result<SessionState, SessionRunError> {
        let id = self
            .spawn_with_listeners(config, local_listeners, context)
            .await?;
        let (state, budget_error) = self.wait_with_budget_error(&id).await?;
        if let Some(error) = budget_error {
            return Err(SessionRunError::Budget(error));
        }
        if state.status != SessionStatus::Done {
            return Err(SessionRunError::Other(
                state
                    .error
                    .clone()
                    .unwrap_or_else(|| "session cancelled".to_string()),
            ));
        }
        Ok(state)
    }

    async fn spawn_with_listeners(
        &self,
        config: SessionConfig,
        local_listeners: Vec<SessionListener>,
        context: SessionRunContext,
    ) -> Result<SessionId, SessionRunError> {
        Self::admit(&context)?;
        let session_id = Uuid::new_v4().to_string();
        let state = SessionState::new(session_id.clone(), config.clone());
        let budget_tracker = context.tracker.clone();
        let driver = {
            let mut inner = self.inner.lock().unwrap();
            if inner.stopping_for_exit {
                return Err(SessionRunError::Other(
                    "session manager is stopping for exit".to_string(),
                ));
            }
            let driver = match inner.drivers.get(&config.agent).cloned() {
                Some(d) => d,
                None => {
                    // Fallback: create a generic adapter for the agent name
                    let fallback_config =
                        crate::runtime::adapter_loader::generic_fallback_adapter(&config.agent);
                    let fallback_driver: Arc<dyn SessionDriver> = Arc::new(
                        crate::runtime::session_adapter::ConfigDrivenDriver::new(fallback_config),
                    );
                    inner
                        .drivers
                        .insert(config.agent.clone(), fallback_driver.clone());
                    fallback_driver
                }
            };
            inner.sessions.insert(
                session_id.clone(),
                SessionEntry {
                    state: state.clone(),
                    local_listeners,
                    live: None,
                    notify: Arc::new(Notify::new()),
                    context,
                    budget_error: None,
                    stop: None,
                    stop_task_active: false,
                    stop_escalated: false,
                    attach_error: None,
                },
            );
            driver
        };

        if let Err(storage_error) = self.persist_state(&state) {
            self.mark_failed(&session_id, storage_error.clone()).await;
            return Err(SessionRunError::Other(storage_error));
        }
        self.trace_spawned(&session_id);
        self.dispatch_event(SessionEvent::Spawned {
            session_id: session_id.clone(),
        });
        self.dispatch_event(SessionEvent::StateChanged {
            session_id: session_id.clone(),
            status: SessionStatus::Starting,
        });
        let preattach_budget = self.spawn_preattach_budget_watch(&session_id, budget_tracker);
        self.spawn_timeout_task(&session_id, config.timeout_secs);

        match driver.start(&session_id, &config).await {
            Ok(handle) => {
                let attached = self.attach_runtime(session_id.clone(), handle, false).await;
                if let Some(abort) = preattach_budget {
                    abort.abort();
                }
                attached?;
                Ok(session_id)
            }
            Err(err) => {
                let outcome = self.finish_start_failure(&session_id, err).await;
                if let Some(abort) = preattach_budget {
                    abort.abort();
                }
                Err(outcome)
            }
        }
    }

    fn spawn_preattach_budget_watch(
        &self,
        session_id: &str,
        tracker: Option<CostTracker>,
    ) -> Option<tokio::task::AbortHandle> {
        let tracker = tracker?;
        let mut watch = tracker.exhausted_watch();
        let manager = self.clone();
        let session_id = session_id.to_string();
        let handle = tokio::spawn(async move {
            if watch.wait_for(|exhausted| *exhausted).await.is_ok() {
                manager.apply_run_budget_exceeded(&session_id, tracker.budget_error());
            }
        });
        Some(handle.abort_handle())
    }

    fn spawn_timeout_task(&self, session_id: &str, timeout_secs: Option<u64>) {
        let Some(timeout_secs) = timeout_secs else {
            return;
        };
        let manager = self.clone();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
            manager
                .mark_timeout_if_still_running(&session_id, timeout_secs)
                .await;
        });
    }

    async fn finish_start_failure(&self, session_id: &str, error: String) -> SessionRunError {
        let tracker = self
            .inner
            .lock()
            .unwrap()
            .sessions
            .get(session_id)
            .and_then(|entry| entry.context.tracker.clone());
        if let Some(tracker) = tracker {
            if tracker.is_latched_exhausted() {
                self.apply_run_budget_exceeded(session_id, tracker.budget_error());
            }
        }
        self.finish_without_output(session_id, Ending::Failed(error.clone()))
            .await;
        let (budget_error, final_error) = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get(session_id) else {
                return SessionRunError::Other(error);
            };
            (entry.budget_error.clone(), entry.state.error.clone())
        };
        match (budget_error, final_error) {
            (Some(budget), _) => SessionRunError::Budget(budget),
            (None, Some(message)) => SessionRunError::Other(message),
            (None, None) => SessionRunError::Other(error),
        }
    }

    pub fn status(&self, id: &str) -> Option<SessionStatus> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(id)
            .map(|entry| entry.state.status.clone())
    }

    pub fn output(&self, id: &str) -> Option<ConfidentValue> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(id)
            .and_then(|entry| entry.state.output.clone())
    }

    pub fn session_state(&self, id: &str) -> Option<SessionState> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(id)
            .map(|entry| entry.state.clone())
    }

    /// Whether any non-terminal session uses this working directory (#763).
    pub fn has_non_terminal_session_using(&self, working_dir: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.stopping_for_exit
            || inner.sessions.values().any(|entry| {
                !entry.state.status.is_terminal()
                    && entry.state.config.working_dir.as_deref() == Some(working_dir)
            })
    }

    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let session_id = id.to_string();
        let run_owner = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(&session_id) else {
                return Err(format!("unknown session id: {}", id));
            };
            if entry.state.status.is_terminal() {
                return Ok(());
            }
            if entry.stop.is_none() {
                entry.stop = Some(StopReason::Cancel);
                entry.state.updated_at = Utc::now();
            }
            entry.context.run_owner.clone()
        };
        self.ensure_stop_task(&session_id, run_owner);
        Ok(())
    }

    async fn cancel_impl(&self, session_id: SessionId) {
        let (controller, cancel_timeout, waiter, timed_out) = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get(&session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            let Some(live) = entry.live.as_ref() else {
                return;
            };
            (
                live.controller.clone(),
                Duration::from_secs(entry.state.config.cancel_timeout_secs),
                entry.notify.clone().notified_owned(),
                entry.stop == Some(StopReason::Timeout),
            )
        };

        // A timeout is forced: SIGKILL the group at once rather than letting
        // a leader that dies on SIGINT leave its group behind. A budget stop
        // and a cancel keep the graceful SIGINT window.
        if timed_out {
            {
                let mut inner = self.inner.lock().unwrap();
                let Some(entry) = inner.sessions.get_mut(&session_id) else {
                    return;
                };
                if entry.state.status.is_terminal() || entry.live.is_none() {
                    return;
                }
                entry.stop_escalated = true;
            }
            if let Err(err) = controller.force_kill().await {
                self.record_kill_failure(&session_id, format!("force kill failed: {}", err), true);
                return;
            }
            // Keep the controller contract that a timeout records one cancel
            // request: a real ProcessController has already published the
            // outcome, so this sends no signal to the killed group.
            let _ = controller.request_cancel().await;
            self.finish_without_output(&session_id, Ending::Cancelled(None))
                .await;
            return;
        }

        let request_error = match controller.request_cancel().await {
            Ok(()) => None,
            Err(err) => Some(format!("cancel request failed: {}", err)),
        };
        if self.stop_task_should_return(&session_id) {
            return;
        }
        if request_error.is_none() && !cancel_timeout.is_zero() {
            tokio::select! {
                _ = waiter => {}
                _ = tokio::time::sleep(cancel_timeout) => {}
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(&session_id) else {
                return;
            };
            if entry.state.status.is_terminal() || entry.live.is_none() {
                return;
            }
            entry.stop_escalated = true;
        }

        match controller.force_kill().await {
            Ok(()) => {
                self.finish_without_output(&session_id, Ending::Cancelled(request_error))
                    .await;
            }
            Err(err) => {
                let error = match request_error {
                    Some(request_error) => {
                        format!("{}; force kill failed: {}", request_error, err)
                    }
                    None => format!("force kill failed: {}", err),
                };
                self.record_kill_failure(&session_id, error, true);
            }
        }
    }

    fn stop_task_should_return(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(session_id)
            .is_none_or(|entry| entry.state.status.is_terminal() || entry.live.is_none())
    }

    fn ensure_stop_task(&self, session_id: &str, run_owner: Option<RunOwner>) {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal()
                || entry.stop.is_none()
                || entry.live.is_none()
                || entry.stop_task_active
            {
                return;
            }
            entry.stop_task_active = true;
        }
        if let Some(owner) = run_owner {
            let manager = self.clone();
            let sid = session_id.to_string();
            if owner
                .spawn_cleanup(async move { manager.cancel_impl(sid).await })
                .is_some()
            {
                return;
            }
        }
        let manager = self.clone();
        let sid = session_id.to_string();
        tokio::spawn(async move { manager.cancel_impl(sid).await });
    }

    /// Wait for a terminal state and capture its run-budget error under the
    /// same lock, so `stop_for_exit` taking the entry cannot turn a budget
    /// failure into a catchable one (#775).
    async fn wait_with_budget_error(
        &self,
        id: &str,
    ) -> Result<(SessionState, Option<BudgetError>), String> {
        loop {
            let waiter = {
                let inner = self.inner.lock().unwrap();
                if let Some(entry) = inner.sessions.get(id) {
                    if entry.state.status.is_terminal() {
                        return Ok((entry.state.clone(), entry.budget_error.clone()));
                    }
                    Some(entry.notify.clone().notified_owned())
                } else if inner.stopping_for_exit {
                    None
                } else {
                    return Err(format!("unknown session id: {}", id));
                }
            };
            match waiter {
                Some(waiter) => waiter.await,
                None => std::future::pending::<()>().await,
            }
        }
    }

    pub async fn wait(&self, id: &str) -> Result<SessionState, String> {
        self.wait_with_budget_error(id)
            .await
            .map(|(state, _)| state)
    }

    pub async fn resume_all(&self) -> Vec<SessionId> {
        self.resume_all_with_context(SessionRunContext::default())
            .await
    }

    /// Resume stored sessions under the run's context (#617). A refused
    /// session leaves its saved file byte for byte unchanged, never calls the
    /// driver and never marks the session failed.
    pub async fn resume_all_with_context(&self, context: SessionRunContext) -> Vec<SessionId> {
        let mut resumed = Vec::new();
        if self.stopping_for_exit() {
            return resumed;
        }
        let Ok(entries) = fs::read_dir(&self.base_dir) else {
            return resumed;
        };

        for dir_entry in entries.flatten() {
            if self.stopping_for_exit() {
                break;
            }
            let path = dir_entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }

            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(state) = serde_json::from_str::<SessionState>(&contents) else {
                continue;
            };
            let session_id = state.id.clone();

            if state.status.is_terminal() {
                self.insert_persisted_state(state, context.clone());
                continue;
            }

            if let Err(err) = Self::admit(&context) {
                let err = err.to_string();
                self.trace_resume_failed(&session_id, &err);
                self.dispatch_event(SessionEvent::ResumeFailed {
                    session_id: session_id.clone(),
                    error: err,
                });
                continue;
            }

            self.insert_persisted_state(state.clone(), context.clone());
            self.trace_resume_attempted(&session_id);
            self.dispatch_event(SessionEvent::ResumeAttempted {
                session_id: session_id.clone(),
            });
            let preattach_budget =
                self.spawn_preattach_budget_watch(&session_id, context.tracker.clone());
            self.spawn_timeout_task(&session_id, state.config.timeout_secs);

            let driver = {
                self.inner
                    .lock()
                    .unwrap()
                    .drivers
                    .get(&state.config.agent)
                    .cloned()
            };

            let Some(driver) = driver else {
                let err = format!("unknown session driver: {}", state.config.agent);
                self.trace_resume_failed(&session_id, &err);
                self.dispatch_event(SessionEvent::ResumeFailed {
                    session_id: session_id.clone(),
                    error: err.clone(),
                });
                let _ = self.finish_start_failure(&session_id, err).await;
                if let Some(abort) = preattach_budget {
                    abort.abort();
                }
                continue;
            };

            match driver.resume(&state).await {
                Ok(Some(handle)) => {
                    let attached = self.attach_runtime(session_id.clone(), handle, true).await;
                    if let Some(abort) = preattach_budget {
                        abort.abort();
                    }
                    if attached.is_ok() {
                        resumed.push(session_id);
                    }
                }
                Ok(None) => {
                    let err = "driver could not resume session".to_string();
                    self.trace_resume_failed(&session_id, &err);
                    self.dispatch_event(SessionEvent::ResumeFailed {
                        session_id: session_id.clone(),
                        error: err.clone(),
                    });
                    let _ = self.finish_start_failure(&session_id, err).await;
                    if let Some(abort) = preattach_budget {
                        abort.abort();
                    }
                }
                Err(err) => {
                    self.trace_resume_failed(&session_id, &err);
                    self.dispatch_event(SessionEvent::ResumeFailed {
                        session_id: session_id.clone(),
                        error: err.clone(),
                    });
                    let _ = self.finish_start_failure(&session_id, err).await;
                    if let Some(abort) = preattach_budget {
                        abort.abort();
                    }
                }
            }
        }

        resumed
    }

    fn insert_persisted_state(&self, state: SessionState, context: SessionRunContext) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .sessions
            .entry(state.id.clone())
            .or_insert(SessionEntry {
                state,
                local_listeners: Vec::new(),
                live: None,
                notify: Arc::new(Notify::new()),
                context,
                budget_error: None,
                stop: None,
                stop_task_active: false,
                stop_escalated: false,
                attach_error: None,
            });
    }

    async fn attach_runtime(
        &self,
        session_id: SessionId,
        handle: SessionRuntimeHandle,
        resumed: bool,
    ) -> Result<(), String> {
        let SessionRuntimeHandle {
            external_session_id,
            process_id,
            mut events,
            controller,
        } = handle;

        let attached = {
            let mut inner = self.inner.lock().unwrap();
            if inner.stopping_for_exit {
                Err("session manager is stopping for exit".to_string())
            } else if let Some(entry) = inner.sessions.get_mut(&session_id) {
                entry.state.external_session_id = external_session_id;
                entry.state.process_id = process_id;
                entry.state.updated_at = Utc::now();
                if !entry.state.status.is_terminal() {
                    entry.state.status = SessionStatus::Running;
                }
                entry.live = Some(LiveSession {
                    controller: controller.clone(),
                });
                let tracker = entry.context.tracker.clone();
                let tracker_watch = tracker.as_ref().map(|t| t.exhausted_watch());
                let run_owner = entry.context.run_owner.clone();
                Ok((entry.state.clone(), tracker, tracker_watch, run_owner))
            } else {
                Err(format!("unknown session id: {}", session_id))
            }
        };
        let (snapshot, tracker, tracker_watch, run_owner) = match attached {
            Ok(attached) => attached,
            Err(error) => {
                if let Err(kill_error) = controller.force_kill().await {
                    eprintln!("session {}: force kill failed: {}", session_id, kill_error);
                }
                return Err(error);
            }
        };

        if let Err(storage_error) = self.persist_state(&snapshot) {
            return Err(self
                .fail_attach(session_id, storage_error, events, controller, resumed)
                .await);
        }
        self.trace_state_changed(&session_id, &SessionStatus::Running);
        self.dispatch_event(SessionEvent::StateChanged {
            session_id: session_id.clone(),
            status: SessionStatus::Running,
        });

        let stop_owner = run_owner.clone();
        let mut guard_abort = None;
        if let (Some(tracker), Some(run_owner)) = (tracker.clone(), run_owner) {
            let guard = BudgetCancelGuard {
                manager: self.clone(),
                session_id: session_id.clone(),
                tracker,
            };
            if let Some(handle) = run_owner.try_spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await
            }) {
                guard_abort = Some(handle.abort_handle());
            }
        }
        if let Some(ref tracker) = tracker {
            if tracker.is_latched_exhausted() {
                self.apply_run_budget_exceeded(&session_id, tracker.budget_error());
            }
        }
        self.ensure_stop_task(&session_id, stop_owner);

        // Owns the manager for as long as the session process lives: the
        // weakly registered manager can only be stopped while a strong
        // reference like this one exists, also after its agent was dropped.
        let manager = self.clone();
        let session_id_for_events = session_id.clone();
        tokio::spawn(async move {
            let mut budget_watch = tracker_watch;
            loop {
                let next = if let Some(ref mut rx) = budget_watch {
                    tokio::select! {
                        biased;
                        reached = async { rx.wait_for(|v| *v).await.is_ok() } => {
                            if reached {
                                if let Some(error) = tracker.as_ref().map(|t| t.budget_error()) {
                                    manager.apply_run_budget_exceeded(
                                        &session_id_for_events,
                                        error,
                                    );
                                }
                            }
                            None
                        }
                        event = events.recv() => Some(event),
                    }
                } else {
                    Some(events.recv().await)
                };

                match next {
                    None => {
                        // The watch fired: keep reading events until the stream
                        // ends, so a late cost is still charged (#617).
                        budget_watch = None;
                    }
                    Some(None) => break,
                    Some(Some(event)) => {
                        manager
                            .handle_driver_event(&session_id_for_events, event)
                            .await;
                    }
                }
            }

            if let Some(abort) = guard_abort {
                abort.abort();
            }

            manager.finish_stream_closed(&session_id_for_events).await;
        });

        Ok(())
    }

    async fn fail_attach(
        &self,
        session_id: SessionId,
        storage_error: String,
        mut events: mpsc::UnboundedReceiver<SessionDriverEvent>,
        controller: Arc<dyn SessionController>,
        resumed: bool,
    ) -> String {
        if resumed {
            self.trace_resume_failed(&session_id, &storage_error);
            self.dispatch_event(SessionEvent::ResumeFailed {
                session_id: session_id.clone(),
                error: storage_error.clone(),
            });
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(entry) = inner.sessions.get_mut(&session_id) {
                entry.attach_error = Some(storage_error.clone());
            }
        }
        match controller.force_kill().await {
            Ok(()) => {
                self.mark_failed(&session_id, storage_error.clone()).await;
            }
            Err(err) => {
                self.record_kill_failure(&session_id, format!("force kill failed: {}", err), false);
            }
        }
        while let Ok(event) = events.try_recv() {
            self.handle_driver_event(&session_id, event).await;
        }
        // Same owner for a failed attach whose kill did not succeed yet.
        let manager = self.clone();
        let session_id_for_events = session_id;
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                manager
                    .handle_driver_event(&session_id_for_events, event)
                    .await;
            }
            manager.finish_stream_closed(&session_id_for_events).await;
        });
        storage_error
    }

    async fn mark_timeout_if_still_running(&self, session_id: &str, timeout_secs: u64) {
        let accepted = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() || entry.stop.is_some() {
                return;
            }
            entry.stop = Some(StopReason::Timeout);
            entry.state.error = Some(format!("session timed out after {}s", timeout_secs));
            entry.state.updated_at = Utc::now();
            entry.state.clone()
        };

        let _ = self.persist_state(&accepted);
        self.ensure_stop_task(session_id, None);
    }

    async fn handle_driver_event(&self, session_id: &str, event: SessionDriverEvent) {
        match event {
            SessionDriverEvent::Progress {
                payload,
                cost_delta_usd,
            } => {
                self.handle_progress(session_id, payload, cost_delta_usd)
                    .await;
            }
            SessionDriverEvent::Cost { delta_usd } => {
                self.handle_cost_delta(session_id, delta_usd).await;
            }
            SessionDriverEvent::TotalCost { total_usd } => {
                self.handle_cost_update(session_id, SessionCostUpdate::FinalTotal(total_usd))
                    .await;
            }
            SessionDriverEvent::Completing => {
                self.transition_status(session_id, SessionStatus::Completing);
            }
            SessionDriverEvent::Completed { result } => {
                self.mark_completed(session_id, result).await;
            }
            SessionDriverEvent::Failed { error } => {
                self.finish_driver_failed(session_id, error).await;
            }
            SessionDriverEvent::Cancelled => {
                self.mark_cancelled(session_id).await;
            }
        }
    }

    fn apply_run_budget_exceeded(&self, session_id: &str, error: BudgetError) {
        let (snapshot, run_owner) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            let run_owner = entry.context.run_owner.clone();
            if entry.stop.is_none() && entry.budget_error.is_none() {
                entry.stop = Some(StopReason::Budget);
                entry.budget_error = Some(error.clone());
                entry.state.budget_exceeded = true;
                entry.state.error = Some(error.to_string());
                entry.state.updated_at = Utc::now();
                (Some(entry.state.clone()), run_owner)
            } else {
                (None, run_owner)
            }
        };
        if let Some(snapshot) = snapshot {
            let _ = self.persist_state(&snapshot);
        }
        // A repeat call still ensures the stop task started before a
        // concurrent run stop can return (#753).
        self.ensure_stop_task(session_id, run_owner);
    }

    /// The one cost helper: raise the session's cost by `increase`, emit
    /// `session_cost` first (positive finite increases only), then charge the
    /// same increase once through `CostTracker::record_usage(0, 0, raw)` and
    /// return the tracker's budget error, if any (#617).
    fn charge_session_cost(
        &self,
        session_id: &str,
        update: SessionCostUpdate,
    ) -> Option<(SessionState, Option<BudgetError>)> {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.sessions.get_mut(session_id)?;
        let current = entry.state.cost_usd;

        let (increase, tracker_raw, new_cost) = match update {
            SessionCostUpdate::Delta(raw) => {
                if raw.is_finite() && raw > 0.0 {
                    let new_cost = current + raw;
                    if new_cost.is_finite() {
                        (Some(raw), Some(raw), Some(new_cost))
                    } else {
                        (None, Some(raw), None)
                    }
                } else {
                    (None, Some(raw), None)
                }
            }
            SessionCostUpdate::FinalTotal(raw) => {
                let final_f32 = raw as f32;
                if !raw.is_finite() || raw < 0.0 || !final_f32.is_finite() {
                    // Never narrow an invalid total: a tiny negative rounds to
                    // -0.0_f32, which `record_usage` would accept as zero.
                    (None, Some(f32::NAN), None)
                } else if final_f32 > current {
                    let increase = final_f32 - current;
                    if increase.is_finite() && increase > 0.0 {
                        (Some(increase), Some(increase), Some(final_f32))
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                }
            }
        };

        if let Some(increase) = increase {
            if let Some(tracer) = entry.context.cost_tracer() {
                tracer.session_cost(session_id, increase);
            }
        }

        let mut budget_error = None;
        if let (Some(raw), Some(tracker)) = (tracker_raw, entry.context.tracker.as_ref()) {
            if tracker.record_usage(0, 0, raw).is_err() {
                budget_error = Some(tracker.budget_error());
            }
        }

        if let Some(new_cost) = new_cost {
            entry.state.cost_usd = new_cost;
            entry.state.updated_at = Utc::now();
        }

        Some((entry.state.clone(), budget_error))
    }

    async fn handle_progress(
        &self,
        session_id: &str,
        payload: ConfidentValue,
        cost_delta_usd: f32,
    ) {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status == SessionStatus::Starting {
                entry.state.status = SessionStatus::Running;
            }
            entry.state.updated_at = Utc::now();
            entry.state.latest_progress = Some(payload.clone());
            let recorded_delta = if cost_delta_usd.is_finite() {
                cost_delta_usd
            } else {
                0.0
            };
            entry.state.progress_events.push(SessionProgress {
                ts: Utc::now(),
                payload: payload.clone(),
                cost_delta_usd: recorded_delta,
            });
        }

        let Some((snapshot, budget_error)) =
            self.charge_session_cost(session_id, SessionCostUpdate::Delta(cost_delta_usd))
        else {
            return;
        };

        let _ = self.persist_state(&snapshot);
        self.trace_progress(session_id, snapshot.cost_usd);
        let message = match &payload.value {
            Value::Text(t) => Some(t.clone()),
            _ => None,
        };
        self.dispatch_event(SessionEvent::Progress {
            session_id: session_id.to_string(),
            payload,
            timestamp: Utc::now(),
            message,
        });
        self.dispatch_event(SessionEvent::BudgetUpdated {
            session_id: session_id.to_string(),
            total_cost_usd: snapshot.cost_usd,
        });
        self.trace_budget_updated(session_id, snapshot.cost_usd);
        if let Some(error) = budget_error {
            self.apply_run_budget_exceeded(session_id, error);
            return;
        }
        self.enforce_budget_if_needed(session_id).await;
    }

    async fn handle_cost_delta(&self, session_id: &str, delta_usd: f32) {
        self.handle_cost_update(session_id, SessionCostUpdate::Delta(delta_usd))
            .await;
    }

    async fn handle_cost_update(&self, session_id: &str, update: SessionCostUpdate) {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            entry.state.updated_at = Utc::now();
        }

        let Some((snapshot, budget_error)) = self.charge_session_cost(session_id, update) else {
            return;
        };

        let _ = self.persist_state(&snapshot);
        self.dispatch_event(SessionEvent::BudgetUpdated {
            session_id: session_id.to_string(),
            total_cost_usd: snapshot.cost_usd,
        });
        self.trace_budget_updated(session_id, snapshot.cost_usd);
        if let Some(error) = budget_error {
            self.apply_run_budget_exceeded(session_id, error);
            return;
        }
        self.enforce_budget_if_needed(session_id).await;
    }

    async fn enforce_budget_if_needed(&self, session_id: &str) {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            let Some(error) = session_budget_error(&entry.state) else {
                return;
            };
            if entry.state.status.is_terminal()
                || entry.stop.is_some()
                || entry.state.budget_exceeded
            {
                return;
            }
            entry.stop = Some(StopReason::Budget);
            entry.state.budget_exceeded = true;
            entry.state.error = Some(error);
        }
        self.ensure_stop_task(session_id, None);
    }

    fn transition_status(&self, session_id: &str, status: SessionStatus) {
        let maybe_snapshot = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status == status {
                return;
            }
            if entry.state.status.is_terminal() {
                return;
            }
            entry.state.status = status.clone();
            entry.state.updated_at = Utc::now();
            Some(entry.state.clone())
        };

        if let Some(snapshot) = maybe_snapshot {
            let _ = self.persist_state(&snapshot);
            self.trace_state_changed(session_id, &status);
            self.dispatch_event(SessionEvent::StateChanged {
                session_id: session_id.to_string(),
                status,
            });
        }
    }

    async fn mark_completed(&self, session_id: &str, result: ConfidentValue) {
        self.transition_status(session_id, SessionStatus::Completing);
        let (result, charge_budget_error) = self.inject_cost(result, session_id);

        let early = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            // A completion after an escalated stop ends at once: the adapter
            // sends it only after the process has exited, so nothing is left
            // to kill.
            if entry.attach_error.is_some()
                || entry
                    .stop
                    .is_some_and(|reason| reason.is_forced() || entry.stop_escalated)
            {
                Some(entry.finish_ending(Ending::Cancelled(None)))
            } else if entry.stop.is_some() {
                None
            } else if let Some(error) = charge_budget_error {
                entry.budget_error = Some(error.clone());
                entry.state.budget_exceeded = true;
                Some(entry.finish_ending(Ending::Failed(error.to_string())))
            } else if let Some(error) = session_budget_error(&entry.state) {
                entry.state.budget_exceeded = true;
                Some(entry.finish_ending(Ending::Failed(error)))
            } else {
                entry
                    .budget_error
                    .clone()
                    .map(|error| entry.finish_ending(Ending::Failed(error.to_string())))
            }
        };
        if let Some((failed, snapshot, notify)) = early {
            self.emit_without_output(session_id, failed, snapshot, notify);
            return;
        }

        let result = self.run_verification(result, session_id).await;

        // Extract verification result for contradiction handling (issue #205).
        let verification_result = Self::extract_verification_result(&result);
        let contradiction_summary = verification_result.as_ref().and_then(|vr| {
            if vr.has_contradictions() {
                let max_severity = vr
                    .contradictions
                    .iter()
                    .map(|c| c.severity)
                    .max()
                    .unwrap_or(ContradictionSeverity::Low);
                Some(ContradictionSummary {
                    count: vr.contradictions.len(),
                    high_severity_count: vr.high_severity_contradictions().len(),
                    max_severity: max_severity.as_str().to_string(),
                    verification_status: vr.status.as_str().to_string(),
                    risk_class: vr.risk_class.as_str().to_string(),
                })
            } else {
                None
            }
        });

        let done = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            // Check the stop again: a timeout, budget or cancel may have been
            // accepted while verification awaited (#763).
            if entry.state.status.is_terminal() {
                return;
            }
            let budget_error = if entry.stop.is_none() {
                entry.budget_error.as_ref().map(|error| error.to_string())
            } else {
                None
            };
            if entry.attach_error.is_some()
                || entry
                    .stop
                    .is_some_and(|reason| reason.is_forced() || entry.stop_escalated)
            {
                Err(entry.finish_ending(Ending::Cancelled(None)))
            } else if let Some(error) = budget_error {
                Err(entry.finish_ending(Ending::Failed(error)))
            } else {
                entry.state.status = SessionStatus::Done;
                entry.state.output = Some(result.clone());
                entry.state.contradiction_summary = contradiction_summary.clone();
                entry.state.updated_at = Utc::now();
                let notify = entry.notify.clone();
                let owner = entry.context.owner.clone();
                entry.live = None;
                Ok((entry.state.clone(), notify, owner))
            }
        };

        let (snapshot, notify, owner) = match done {
            Ok(done) => done,
            Err((failed, snapshot, notify)) => {
                self.emit_without_output(session_id, failed, snapshot, notify);
                return;
            }
        };

        let _ = self.persist_state(&snapshot);
        self.trace_completed(session_id, snapshot.cost_usd);
        let duration_secs =
            (Utc::now() - snapshot.started_at).num_milliseconds().max(0) as f64 / 1000.0;
        self.dispatch_event(SessionEvent::Completed {
            session_id: session_id.to_string(),
            result,
            duration_secs,
            final_status: SessionStatus::Done,
        });

        // Emit contradiction event and signal warden if contradictions found (issue #205).
        if let Some(ref summary) = contradiction_summary {
            self.dispatch_event(SessionEvent::ContradictionDetected {
                session_id: session_id.to_string(),
                contradiction_count: summary.count,
                high_severity_count: summary.high_severity_count,
                max_severity: summary.max_severity.clone(),
                verification_status: summary.verification_status.clone(),
                risk_class: summary.risk_class.clone(),
            });

            // Signal warden for contradiction handling.
            // With an owner (#679) the signal names the agent that started the
            // session and carries its instance, so a replaced origin cannot
            // act on the instance that inherited the name. Without one, the
            // adapter name still targets the current instance.
            let (agent_name, origin) = match &owner {
                Some(owner) => (owner.agent.clone(), Some(owner.instance_id)),
                None => (snapshot.config.agent.clone(), None),
            };
            let signal = AgentSignal::Contradiction {
                agent_name,
                detail: format!(
                    "{} contradiction(s) detected ({} high severity)",
                    summary.count, summary.high_severity_count
                ),
                severity: summary.max_severity.clone(),
            };
            self.send_warden_signal(match origin {
                Some(origin) => AgentSignal::From {
                    origin,
                    signal: Box::new(signal),
                },
                None => signal,
            });
        }

        self.dispatch_event(SessionEvent::StateChanged {
            session_id: session_id.to_string(),
            status: SessionStatus::Done,
        });
        notify.notify_waiters();
    }

    async fn finish_without_output(&self, session_id: &str, fallback: Ending) {
        let (failed, snapshot, notify) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            entry.finish_ending(fallback)
        };
        self.emit_without_output(session_id, failed, snapshot, notify);
    }

    fn emit_without_output(
        &self,
        session_id: &str,
        failed: bool,
        snapshot: SessionState,
        notify: Arc<Notify>,
    ) {
        let _ = self.persist_state(&snapshot);
        if failed {
            let error = snapshot
                .error
                .clone()
                .unwrap_or_else(|| "session failed".to_string());
            self.trace_failed(session_id, &error);
            self.dispatch_event(SessionEvent::Failed {
                session_id: session_id.to_string(),
                error,
            });
            self.dispatch_event(SessionEvent::StateChanged {
                session_id: session_id.to_string(),
                status: SessionStatus::Failed,
            });
        } else {
            self.trace_cancelled(session_id);
            self.dispatch_event(SessionEvent::Cancelled {
                session_id: session_id.to_string(),
            });
            self.dispatch_event(SessionEvent::StateChanged {
                session_id: session_id.to_string(),
                status: SessionStatus::Cancelled,
            });
        }
        notify.notify_waiters();
    }

    async fn mark_failed(&self, session_id: &str, error: String) {
        self.finish_without_output(session_id, Ending::Failed(error))
            .await;
    }

    async fn mark_cancelled(&self, session_id: &str) {
        self.finish_without_output(session_id, Ending::Cancelled(None))
            .await;
    }

    async fn finish_driver_failed(&self, session_id: &str, error: String) {
        self.finish_without_output(session_id, Ending::Failed(error))
            .await;
    }

    async fn finish_stream_closed(&self, session_id: &str) {
        let controller = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            let Some(live) = entry.live.as_ref() else {
                return;
            };
            live.controller.clone()
        };
        if let Err(err) = controller.force_kill().await {
            self.record_kill_failure(session_id, format!("force kill failed: {}", err), false);
            return;
        }
        let fallback = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            let stream_closed = "session driver event stream closed".to_string();
            if entry.stop.is_none() {
                entry
                    .budget_error
                    .as_ref()
                    .map(|error| error.to_string())
                    .unwrap_or(stream_closed)
            } else {
                stream_closed
            }
        };
        self.finish_without_output(session_id, Ending::Failed(fallback))
            .await;
    }

    fn record_kill_failure(&self, session_id: &str, error: String, stop_task_failed: bool) {
        let snapshot = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if entry.state.status.is_terminal() {
                return;
            }
            entry.state.error = Some(error.clone());
            entry.state.updated_at = Utc::now();
            if stop_task_failed {
                entry.stop_task_active = false;
            }
            entry.state.clone()
        };
        let _ = self.persist_state(&snapshot);
        self.trace_failed(session_id, &error);
    }

    fn inject_cost(
        &self,
        result: ConfidentValue,
        session_id: &str,
    ) -> (ConfidentValue, Option<BudgetError>) {
        let incoming_confidence = result.confidence;
        match result.value {
            Value::Record(mut fields) => {
                // The adapter's parse_final() writes total_cost_usd into
                // fields["cost_usd"] via result_mapping. Take that as the
                // authoritative final total; compare as f32 and charge only
                // the excess so no f64 ghost remainder is charged (#617).
                let adapter_cost = fields
                    .get("cost_usd")
                    .and_then(|cv| match &cv.value {
                        Value::Number(n) => Some(*n),
                        _ => None,
                    })
                    .unwrap_or(0.0);

                let Some((snapshot, budget_error)) = self
                    .charge_session_cost(session_id, SessionCostUpdate::FinalTotal(adapter_cost))
                else {
                    return (
                        ConfidentValue {
                            value: Value::Record(fields),
                            confidence: result.confidence,
                            source: result.source,
                        },
                        None,
                    );
                };

                let resolved_cost = snapshot.cost_usd as f64;

                let _ = self.persist_state(&snapshot);
                self.dispatch_event(SessionEvent::BudgetUpdated {
                    session_id: session_id.to_string(),
                    total_cost_usd: snapshot.cost_usd,
                });
                self.trace_budget_updated(session_id, snapshot.cost_usd);

                if fields.contains_key("cost_usd") {
                    fields.insert(
                        "cost_usd".to_string(),
                        ConfidentValue::deterministic(Value::Number(resolved_cost)),
                    );
                    (
                        ConfidentValue::from_agent_result_keeping_unknown(
                            fields,
                            incoming_confidence,
                        ),
                        budget_error,
                    )
                } else {
                    (
                        ConfidentValue {
                            value: Value::Record(fields),
                            confidence: result.confidence,
                            source: result.source,
                        },
                        budget_error,
                    )
                }
            }
            other => (
                ConfidentValue {
                    value: other,
                    confidence: result.confidence,
                    source: result.source,
                },
                None,
            ),
        }
    }

    /// Run the verification engine (if configured) on a completed session result.
    /// Updates metadata.verification from Pending to the resolved status.
    async fn run_verification(&self, result: ConfidentValue, session_id: &str) -> ConfidentValue {
        let engine = match &self.verification_engine {
            Some(e) => Arc::clone(e),
            None => return result,
        };

        // Use the session's working_dir (set by `isolate worktree`), or fall
        // back to the process working directory so the ReferenceValidator can
        // check claimed files against the actual project.
        let working_dir = self
            .session_state(session_id)
            .and_then(|s| s.config.working_dir.clone())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok());

        let (fields, claims) =
            crate::runtime::verification_engine::extract_verification_inputs(&result);

        let ctx = crate::runtime::verification_engine::VerificationContext {
            working_dir,
            agent_fields: fields,
            claims,
        };

        let vr = engine.verify(&ctx).await;
        crate::runtime::verification_engine::inject_resolved_verification(result, vr)
    }

    /// Extract a VerificationResult from the metadata.verification field of
    /// a completed AgentResult ConfidentValue (issue #205).
    fn extract_verification_result(result: &ConfidentValue) -> Option<VerificationResult> {
        let fields = match &result.value {
            Value::Record(f) => f,
            _ => return None,
        };
        let cv = fields.get("metadata")?;
        let meta = match &cv.value {
            Value::Record(m) => m,
            _ => return None,
        };
        meta.get("verification")
            .and_then(|cv| VerificationResult::from_value(&cv.value))
    }

    /// Send a signal to the warden (non-blocking, drop-on-full consistent with
    /// event bus design; Principle V).
    fn send_warden_signal(&self, signal: AgentSignal) {
        let tx = self.warden_signal_tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            if tx.try_send(signal).is_err() {
                if let Some(ref t) = self.tracer {
                    t.event_delivery_failed(
                        "session.contradiction",
                        "warden_signal",
                        "full_or_closed",
                    );
                }
            }
        }
    }

    fn persist_state(&self, state: &SessionState) -> Result<(), String> {
        let inner = self.inner.lock().unwrap();
        if inner.stopping_for_exit {
            return Ok(());
        }
        write_state(&self.base_dir, state)
    }

    fn dispatch_event(&self, event: SessionEvent) {
        let listeners = {
            let inner = self.inner.lock().unwrap();
            let session_id = session_id_of(&event);
            let mut listeners: Vec<SessionListener> = inner.listeners.values().cloned().collect();
            if let Some(session_id) = session_id {
                if let Some(entry) = inner.sessions.get(session_id) {
                    listeners.extend(entry.local_listeners.iter().cloned());
                }
            }
            listeners
        };

        for listener in listeners {
            listener(event.clone());
        }

        // Publish to EventBus if available (Principle VIII: traced)
        let bus = self.event_bus.lock().unwrap().clone();
        if let Some(ref bus) = bus {
            if let Some(payload) = session_event_to_payload(&event) {
                match bus.try_read() {
                    Ok(bus) => {
                        let delivered = bus.publish(&payload);
                        if let Some(ref t) = self.tracer {
                            t.event_emit("session_manager", &payload.event_name, delivered);
                        }
                    }
                    Err(_) => {
                        // Principle V: bounded, drop-on-contention with trace
                        if let Some(ref t) = self.tracer {
                            t.event_delivery_failed(
                                &payload.event_name,
                                "event_bus",
                                "lock_contention",
                            );
                        }
                    }
                }
            }
        }
    }

    fn trace_spawned(&self, session_id: &str) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_spawned(session_id);
        }
    }

    fn trace_state_changed(&self, session_id: &str, status: &SessionStatus) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_state_changed(session_id, status.as_str());
        }
    }

    fn trace_progress(&self, session_id: &str, total_cost_usd: f32) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_progress(session_id, total_cost_usd);
        }
    }

    fn trace_budget_updated(&self, session_id: &str, total_cost_usd: f32) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_budget_updated(session_id, total_cost_usd);
        }
    }

    fn trace_completed(&self, session_id: &str, total_cost_usd: f32) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_completed(session_id, total_cost_usd);
        }
    }

    fn trace_failed(&self, session_id: &str, error: &str) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_failed(session_id, error);
        }
    }

    fn trace_cancelled(&self, session_id: &str) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_cancelled(session_id);
        }
    }

    fn trace_resume_attempted(&self, session_id: &str) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_resume_attempted(session_id);
        }
    }

    fn trace_resume_failed(&self, session_id: &str, error: &str) {
        if let Some(ref tracer) = self.tracer {
            tracer.session_resume_failed(session_id, error);
        }
    }
}

fn session_id_of(event: &SessionEvent) -> Option<&str> {
    match event {
        SessionEvent::Spawned { session_id }
        | SessionEvent::StateChanged { session_id, .. }
        | SessionEvent::Progress { session_id, .. }
        | SessionEvent::BudgetUpdated { session_id, .. }
        | SessionEvent::Completed { session_id, .. }
        | SessionEvent::Failed { session_id, .. }
        | SessionEvent::Cancelled { session_id }
        | SessionEvent::ResumeAttempted { session_id }
        | SessionEvent::ResumeFailed { session_id, .. }
        | SessionEvent::ContradictionDetected { session_id, .. } => Some(session_id.as_str()),
    }
}

fn session_event_to_payload(event: &SessionEvent) -> Option<EventPayload> {
    let text = |s: &str| ConfidentValue::deterministic(Value::Text(s.to_string()));
    let num = |n: f64| ConfidentValue::deterministic(Value::Number(n));

    match event {
        SessionEvent::Progress {
            session_id,
            payload,
            timestamp,
            message,
        } => {
            let mut fields = HashMap::new();
            fields.insert("session_id".to_string(), text(session_id));
            fields.insert("timestamp".to_string(), text(&timestamp.to_rfc3339()));
            fields.insert("output".to_string(), payload.clone());
            if let Some(msg) = message {
                fields.insert("message".to_string(), text(msg));
            }
            Some(EventPayload {
                event_name: "session.progress".to_string(),
                args: vec![payload.clone()],
                source_agent: "session_manager".to_string(),
                fields,
            })
        }
        SessionEvent::Completed {
            session_id,
            result,
            duration_secs,
            final_status,
        } => {
            let mut fields = HashMap::new();
            fields.insert("session_id".to_string(), text(session_id));
            fields.insert("result".to_string(), result.clone());
            fields.insert("duration_secs".to_string(), num(*duration_secs));
            fields.insert("final_status".to_string(), text(final_status.as_str()));
            Some(EventPayload {
                event_name: "session.complete".to_string(),
                args: vec![result.clone()],
                source_agent: "session_manager".to_string(),
                fields,
            })
        }
        SessionEvent::Failed { session_id, error } => {
            let mut fields = HashMap::new();
            fields.insert("session_id".to_string(), text(session_id));
            fields.insert("error".to_string(), text(error));
            Some(EventPayload {
                event_name: "session.failed".to_string(),
                args: vec![text(error)],
                source_agent: "session_manager".to_string(),
                fields,
            })
        }
        SessionEvent::Cancelled { session_id } => {
            let mut fields = HashMap::new();
            fields.insert("session_id".to_string(), text(session_id));
            Some(EventPayload {
                event_name: "session.cancelled".to_string(),
                args: vec![text(session_id)],
                source_agent: "session_manager".to_string(),
                fields,
            })
        }
        SessionEvent::ContradictionDetected {
            session_id,
            contradiction_count,
            high_severity_count,
            max_severity,
            verification_status,
            risk_class,
        } => {
            let mut fields = HashMap::new();
            fields.insert("session_id".to_string(), text(session_id));
            fields.insert(
                "contradiction_count".to_string(),
                num(*contradiction_count as f64),
            );
            fields.insert(
                "high_severity_count".to_string(),
                num(*high_severity_count as f64),
            );
            fields.insert("max_severity".to_string(), text(max_severity));
            fields.insert("verification_status".to_string(), text(verification_status));
            fields.insert("risk_class".to_string(), text(risk_class));
            Some(EventPayload {
                event_name: "session.contradiction".to_string(),
                args: vec![num(*contradiction_count as f64)],
                source_agent: "session_manager".to_string(),
                fields,
            })
        }
        // Other events (Spawned, StateChanged, BudgetUpdated, Resume*) are internal
        _ => None,
    }
}

pub fn default_session_dir(root: impl AsRef<Path>) -> PathBuf {
    root.as_ref().join(".forge-data").join("sessions")
}

fn state_path(base_dir: &Path, session_id: &str) -> PathBuf {
    base_dir.join(format!("{}.json", session_id))
}

fn write_state(base_dir: &Path, state: &SessionState) -> Result<(), String> {
    crate::runtime::persistence::ensure_directory(base_dir).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    fs::write(state_path(base_dir, &state.id), json).map_err(|e| e.to_string())
}

/// Stop every manager's live sessions before the process exits (#803).
///
/// The stop flag is set under the registry lock and the live managers are
/// taken out; the lock is released before awaiting their stops together.
pub async fn stop_all_for_exit() {
    let _ = SessionStop::global().stop(Duration::from_secs(5)).await;
}

pub fn new_shared_default_session_manager(tracer: Option<Tracer>) -> SharedSessionManager {
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let manager = SessionManager::new(default_session_dir(&root))
        .with_tracer(tracer)
        .with_verification_engine(
            crate::runtime::verification_engine::VerificationEngine::coding_session(),
        );

    // Auto-register adapters from the resolution chain:
    //   1. Project local: ./adapters/{name}/ADAPTER.toml
    //   2. Built-in: {exe_dir}/adapters/{name}/ADAPTER.toml
    let mut adapter_dirs = vec![root.join("adapters")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            adapter_dirs.push(exe_dir.join("adapters"));
        }
    }

    for dir in &adapter_dirs {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let toml_path = entry.path().join("ADAPTER.toml");
                if toml_path.exists() {
                    match crate::runtime::adapter_loader::parse_adapter_toml(&toml_path) {
                        Ok(config) => {
                            let name = config.name.clone();
                            let driver = Arc::new(
                                crate::runtime::session_adapter::ConfigDrivenDriver::new(config),
                            );
                            manager.register_driver(name, driver);
                        }
                        Err(e) => {
                            eprintln!(
                                "warning: failed to load adapter {}: {}",
                                toml_path.display(),
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    Arc::new(manager)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    fn text(s: &str) -> ConfidentValue {
        ConfidentValue::from_skill(Value::Text(s.to_string()), 0.8)
    }

    #[test]
    fn base_version_session_json_loads_and_unknown_survives_save_and_load() {
        // JSON in the shape written by the base version (confidence as a
        // number, source as `{"LLMDirect": …}`), not the new `Option` shape.
        let base_json = r#"{
            "id": "base-session",
            "config": {
                "name": "review", "agent": "fake", "prompt": null, "tools": [],
                "timeout_secs": null, "budget_usd": null, "gives": null,
                "cancel_timeout_secs": 5, "working_dir": null
            },
            "status": "Done",
            "external_session_id": null, "process_id": null,
            "started_at": "2026-12-31T00:00:00Z", "updated_at": "2026-12-31T00:00:00Z",
            "cost_usd": 0.0, "budget_exceeded": false, "latest_progress": null,
            "progress_events": [], "output": {
                "value": {"Text": "done"}, "confidence": 0.85,
                "source": {"LLMDirect": 0.85}
            },
            "error": null, "contradiction_summary": null
        }"#;
        let state: SessionState = serde_json::from_str(base_json).expect("base JSON loads");
        assert_eq!(state.output.as_ref().unwrap().confidence, Some(0.85));

        let mut state = state;
        state.output = Some(ConfidentValue::unknown(Value::Text("done".into())));
        let saved = serde_json::to_string_pretty(&state).unwrap();
        assert!(saved.contains("\"confidence\": null"), "{saved}");
        let reloaded: SessionState = serde_json::from_str(&saved).expect("unknown reloads");
        assert_eq!(reloaded.output.as_ref().unwrap().confidence, None);
        assert_eq!(
            reloaded.output.as_ref().unwrap().source,
            crate::types::ConfidenceSource::Unknown
        );
    }

    async fn spawn_inject_cost_session(manager: &SessionManager) -> SessionId {
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| runtime_keepalive(Arc::new(TestController::default()))),
                resume_factory: None,
            }),
        );
        manager
            .spawn(SessionConfig::new("review", "fake"))
            .await
            .expect("spawn session")
    }

    fn inject_cost_record(with_confidence: bool) -> HashMap<String, ConfidentValue> {
        let mut fields = HashMap::new();
        fields.insert(
            "cost_usd".to_string(),
            ConfidentValue::from_skill(Value::Number(0.25), 0.85),
        );
        fields.insert(
            "plan".to_string(),
            ConfidentValue::from_skill(Value::Text("done".into()), 0.85),
        );
        if with_confidence {
            fields.insert(
                "confidence".to_string(),
                ConfidentValue::deterministic(Value::Number(0.9)),
            );
        }
        fields
    }

    #[tokio::test]
    async fn inject_cost_keeps_unknown_confidence() {
        let (_dir, manager) = temp_manager();
        let session_id = spawn_inject_cost_session(&manager).await;
        for with_number in [false, true] {
            let mut result =
                ConfidentValue::unknown(Value::Record(inject_cost_record(with_number)));
            for pass in 0..2 {
                let (injected, budget_error) = manager.inject_cost(result, &session_id);
                assert!(budget_error.is_none());
                assert_eq!(
                    injected.confidence, None,
                    "pass {pass} number {with_number}"
                );
                assert_eq!(injected.source, crate::types::ConfidenceSource::Unknown);
                let Value::Record(fields) = &injected.value else {
                    panic!("expected Record");
                };
                let field = &fields["confidence"];
                if with_number {
                    assert!(matches!(field.value, Value::Number(n) if (n - 0.9).abs() < 1e-9));
                    assert_eq!(field.confidence, Some(1.0));
                } else {
                    assert!(matches!(field.value, Value::Unit));
                    assert_eq!(field.confidence, None);
                }
                result = injected;
            }
        }
    }

    #[tokio::test]
    async fn inject_cost_known_record_matches_base() {
        let (_dir, manager) = temp_manager();
        let session_id = spawn_inject_cost_session(&manager).await;

        let known = ConfidentValue::from_skill(Value::Record(inject_cost_record(true)), 0.8);
        let (injected, budget_error) = manager.inject_cost(known, &session_id);
        assert!(budget_error.is_none());
        assert_eq!(injected.confidence, Some(0.9));
        assert_eq!(
            injected.source,
            crate::types::ConfidenceSource::Derived(0.9)
        );
        let Value::Record(fields) = &injected.value else {
            panic!("expected Record");
        };
        assert!(matches!(fields["cost_usd"].value, Value::Number(n) if n == 0.25));
        assert_eq!(fields["cost_usd"].confidence, Some(1.0));
        assert!(matches!(fields["confidence"].value, Value::Number(n) if n == 0.9));
        assert_eq!(fields["confidence"].confidence, Some(1.0));
        assert_eq!(fields["plan"].confidence, Some(0.85));

        let missing = ConfidentValue::from_skill(Value::Record(inject_cost_record(false)), 0.8);
        let (injected, budget_error) = manager.inject_cost(missing, &session_id);
        assert!(budget_error.is_none());
        assert_eq!(injected.confidence, Some(0.0));
        assert_eq!(
            injected.source,
            crate::types::ConfidenceSource::Derived(0.0)
        );
        let Value::Record(fields) = &injected.value else {
            panic!("expected Record");
        };
        assert!(matches!(fields["confidence"].value, Value::Number(n) if n == 0.0));
        assert_eq!(fields["confidence"].confidence, Some(1.0));
    }

    fn temp_manager() -> (TempDir, SessionManager) {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(default_session_dir(dir.path()));
        (dir, manager)
    }

    #[derive(Default)]
    struct TestController {
        cancel_requests: AtomicUsize,
        kill_requests: AtomicUsize,
    }

    #[async_trait]
    impl SessionController for TestController {
        async fn request_cancel(&self) -> Result<(), String> {
            self.cancel_requests.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn force_kill(&self) -> Result<(), String> {
            self.kill_requests.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct ScriptedDriver {
        factory: Arc<dyn Fn() -> SessionRuntimeHandle + Send + Sync>,
        resume_factory: Option<Arc<dyn Fn() -> Option<SessionRuntimeHandle> + Send + Sync>>,
    }

    #[async_trait]
    impl SessionDriver for ScriptedDriver {
        async fn start(
            &self,
            _session_id: &str,
            _config: &SessionConfig,
        ) -> Result<SessionRuntimeHandle, String> {
            Ok((self.factory)())
        }

        async fn resume(
            &self,
            _state: &SessionState,
        ) -> Result<Option<SessionRuntimeHandle>, String> {
            match &self.resume_factory {
                Some(factory) => Ok(factory()),
                None => Ok(None),
            }
        }
    }

    fn runtime_with_events(
        controller: Arc<TestController>,
        events: Vec<SessionDriverEvent>,
    ) -> SessionRuntimeHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        for event in events {
            tx.send(event).unwrap();
        }
        drop(tx);
        SessionRuntimeHandle {
            external_session_id: Some("driver-123".to_string()),
            process_id: Some(4321),
            events: rx,
            controller,
        }
    }

    fn runtime_keepalive(controller: Arc<TestController>) -> SessionRuntimeHandle {
        let (tx, rx) = mpsc::unbounded_channel::<SessionDriverEvent>();
        tokio::spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        SessionRuntimeHandle {
            external_session_id: None,
            process_id: None,
            events: rx,
            controller,
        }
    }

    fn runtime_keepalive_with_events(
        controller: Arc<TestController>,
        events: Vec<SessionDriverEvent>,
    ) -> SessionRuntimeHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for event in events {
                let _ = tx.send(event);
            }
            std::future::pending::<()>().await;
        });
        SessionRuntimeHandle {
            external_session_id: None,
            process_id: None,
            events: rx,
            controller,
        }
    }

    // Builds a Record ConfidentValue shaped like an AgentResult the adapter's
    // parse_final() would produce — with `cost_usd` already populated from
    // `total_cost_usd` in the raw CLI output.
    fn agent_result_with_cost(cost: f64) -> ConfidentValue {
        let mut fields = HashMap::new();
        fields.insert(
            "cost_usd".to_string(),
            ConfidentValue::from_skill(Value::Number(cost), 0.85),
        );
        fields.insert(
            "plan".to_string(),
            ConfidentValue::from_skill(Value::Text("done".to_string()), 0.85),
        );
        ConfidentValue::from_agent_result(fields)
    }

    // Regression for #272: the Claude CLI (stream-json) only reports cost at
    // completion via total_cost_usd — no per-event cost deltas. inject_cost()
    // must use the adapter-reported total instead of clobbering with the
    // (unfed) session accumulator.
    #[tokio::test]
    async fn completion_cost_usd_from_adapter_overrides_empty_accumulator() {
        let (_dir, manager) = temp_manager();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![
                            // Streaming progress without any cost delta —
                            // matches Claude's assistant events.
                            SessionDriverEvent::Progress {
                                payload: text("thinking"),
                                cost_delta_usd: 0.0,
                            },
                            SessionDriverEvent::Completing,
                            SessionDriverEvent::Completed {
                                result: agent_result_with_cost(0.12),
                            },
                        ],
                    )
                }),
                resume_factory: None,
            }),
        );

        let state = manager
            .run_to_completion(SessionConfig::new("review", "fake"), Vec::new())
            .await
            .unwrap();

        assert_eq!(state.status, SessionStatus::Done);
        // Session state must reflect the adapter's authoritative total.
        assert!(
            (state.cost_usd - 0.12).abs() < 1e-4,
            "state.cost_usd = {}",
            state.cost_usd
        );

        // The returned AgentResult must carry the same value.
        let output = manager.output(&state.id).unwrap();
        let Value::Record(fields) = &output.value else {
            panic!("expected Record output, got {:?}", output.value);
        };
        let Value::Number(cost) = &fields["cost_usd"].value else {
            panic!(
                "expected Number cost_usd, got {:?}",
                fields["cost_usd"].value
            );
        };
        // f32 round-trip tolerance — cost_usd is stored as f32 in SessionState.
        assert!((cost - 0.12).abs() < 1e-4, "output cost_usd = {cost}");
    }

    // Inverse direction: when streaming deltas already exceed the adapter's
    // final number (e.g. an adapter that over-reports mid-flight), we keep the
    // accumulator. inject_cost takes the max of the two.
    #[tokio::test]
    async fn completion_cost_usd_preserves_larger_accumulator() {
        let (_dir, manager) = temp_manager();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![
                            SessionDriverEvent::Progress {
                                payload: text("step"),
                                cost_delta_usd: 0.30,
                            },
                            SessionDriverEvent::Completing,
                            SessionDriverEvent::Completed {
                                result: agent_result_with_cost(0.10),
                            },
                        ],
                    )
                }),
                resume_factory: None,
            }),
        );

        let state = manager
            .run_to_completion(SessionConfig::new("review", "fake"), Vec::new())
            .await
            .unwrap();

        assert_eq!(state.status, SessionStatus::Done);
        assert!(
            (state.cost_usd - 0.30).abs() < 1e-4,
            "state.cost_usd = {}",
            state.cost_usd
        );
    }

    #[tokio::test]
    async fn lifecycle_runs_start_to_complete() {
        let (_dir, manager) = temp_manager();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![
                            SessionDriverEvent::Progress {
                                payload: text("working"),
                                cost_delta_usd: 0.2,
                            },
                            SessionDriverEvent::Completing,
                            SessionDriverEvent::Completed {
                                result: text("done"),
                            },
                        ],
                    )
                }),
                resume_factory: None,
            }),
        );

        let state = manager
            .run_to_completion(SessionConfig::new("review", "fake"), Vec::new())
            .await
            .unwrap();

        assert_eq!(state.status, SessionStatus::Done);
        assert!((state.cost_usd - 0.2).abs() < f32::EPSILON);
        assert_eq!(
            manager.output(&state.id).unwrap().value.to_string(),
            "done".to_string()
        );
    }

    #[tokio::test]
    async fn cancel_escalates_to_force_kill_after_timeout() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(TestController::default());
        let controller_for_driver = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || runtime_keepalive(controller_for_driver.clone())),
                resume_factory: None,
            }),
        );

        let mut config = SessionConfig::new("review", "fake");
        config.cancel_timeout_secs = 0;
        let session_id = manager.spawn(config).await.unwrap();
        manager.cancel(&session_id).unwrap();
        let state = manager.wait(&session_id).await.unwrap();

        assert_eq!(state.status, SessionStatus::Cancelled);
        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
        assert_eq!(controller.kill_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resume_all_reattaches_running_sessions() {
        let (dir, manager) = temp_manager();
        let mut persisted = SessionState::new(
            "resume-me".to_string(),
            SessionConfig::new("review", "fake"),
        );
        persisted.status = SessionStatus::Running;
        persisted.updated_at = Utc::now();
        manager.persist_state(&persisted).unwrap();

        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![SessionDriverEvent::Completed {
                            result: text("resumed"),
                        }],
                    )
                }),
                resume_factory: Some(Arc::new(|| {
                    Some(runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![SessionDriverEvent::Completed {
                            result: text("resumed"),
                        }],
                    ))
                })),
            }),
        );

        let reloaded = SessionManager::new(default_session_dir(dir.path()));
        reloaded.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![SessionDriverEvent::Completed {
                            result: text("resumed"),
                        }],
                    )
                }),
                resume_factory: Some(Arc::new(|| {
                    Some(runtime_with_events(
                        Arc::new(TestController::default()),
                        vec![SessionDriverEvent::Completed {
                            result: text("resumed"),
                        }],
                    ))
                })),
            }),
        );

        let resumed = reloaded.resume_all().await;
        assert_eq!(resumed, vec!["resume-me".to_string()]);
        let state = reloaded.wait("resume-me").await.unwrap();
        assert_eq!(state.status, SessionStatus::Done);
    }

    #[tokio::test]
    async fn budget_exceeded_triggers_cancel() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(TestController::default());
        let controller_for_driver = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || {
                    runtime_keepalive_with_events(
                        controller_for_driver.clone(),
                        vec![SessionDriverEvent::Progress {
                            payload: text("expensive"),
                            cost_delta_usd: 2.5,
                        }],
                    )
                }),
                resume_factory: None,
            }),
        );

        let mut config = SessionConfig::new("review", "fake");
        config.budget_usd = Some(1.0);
        config.cancel_timeout_secs = 0;
        let session_id = manager.spawn(config).await.unwrap();
        let state = manager.wait(&session_id).await.unwrap();

        assert_eq!(state.status, SessionStatus::Cancelled);
        assert!(state.budget_exceeded);
        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn timeout_triggers_cancel() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(TestController::default());
        let controller_for_driver = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || runtime_keepalive(controller_for_driver.clone())),
                resume_factory: None,
            }),
        );

        let mut config = SessionConfig::new("review", "fake");
        config.timeout_secs = Some(0);
        config.cancel_timeout_secs = 0;
        let session_id = manager.spawn(config).await.unwrap();
        let state = manager.wait(&session_id).await.unwrap();

        assert_eq!(state.status, SessionStatus::Cancelled);
        assert_eq!(state.error.as_deref(), Some("session timed out after 0s"));
        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
    }

    #[derive(Default)]
    struct EndingController {
        manager: Mutex<Option<SessionManager>>,
        session_id: Mutex<Option<String>>,
        cancel_requests: AtomicUsize,
        kill_requests: AtomicUsize,
    }

    #[async_trait]
    impl SessionController for EndingController {
        async fn request_cancel(&self) -> Result<(), String> {
            self.cancel_requests.fetch_add(1, Ordering::SeqCst);
            let manager = self
                .manager
                .lock()
                .unwrap()
                .clone()
                .expect("manager installed");
            let id = self
                .session_id
                .lock()
                .unwrap()
                .clone()
                .expect("session id recorded");
            manager.mark_cancelled(&id).await;
            Ok(())
        }

        async fn force_kill(&self) -> Result<(), String> {
            self.kill_requests.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct EndingDriver {
        controller: Arc<EndingController>,
    }

    #[async_trait]
    impl SessionDriver for EndingDriver {
        async fn start(
            &self,
            session_id: &str,
            _config: &SessionConfig,
        ) -> Result<SessionRuntimeHandle, String> {
            *self.controller.session_id.lock().unwrap() = Some(session_id.to_string());
            let (tx, rx) = mpsc::unbounded_channel();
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

        async fn resume(
            &self,
            _state: &SessionState,
        ) -> Result<Option<SessionRuntimeHandle>, String> {
            Ok(None)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_impl_ends_without_force_kill_when_request_cancel_completes_session() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(EndingController::default());
        *controller.manager.lock().unwrap() = Some(manager.clone());
        manager.register_driver(
            "ending",
            Arc::new(EndingDriver {
                controller: controller.clone(),
            }),
        );
        let mut config = SessionConfig::new("review", "ending");
        config.cancel_timeout_secs = 30;
        let session_id = manager.spawn(config).await.unwrap();

        let start = tokio::time::Instant::now();
        manager.cancel_impl(session_id).await;

        assert_eq!(controller.cancel_requests.load(Ordering::SeqCst), 1);
        assert_eq!(controller.kill_requests.load(Ordering::SeqCst), 0);
        assert_eq!(tokio::time::Instant::now(), start);
    }

    #[tokio::test]
    async fn persist_after_stop_for_exit_does_not_overwrite_cancelled_state() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(TestController::default());
        let driver_controller = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || runtime_keepalive(driver_controller.clone())),
                resume_factory: None,
            }),
        );
        let mut config = SessionConfig::new("review", "fake");
        config.cancel_timeout_secs = 30;
        let id = manager.spawn(config).await.unwrap();
        let snapshot_before_stop = manager.session_state(&id).unwrap();
        manager.cancel(&id).unwrap();
        manager.stop_for_exit().await;

        let path = state_path(&manager.base_dir, &id);
        let cancelled: SessionState =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cancelled.status, SessionStatus::Cancelled);
        assert_eq!(controller.kill_requests.load(Ordering::SeqCst), 1);

        manager.persist_state(&snapshot_before_stop).unwrap();
        let after: SessionState =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after.status, SessionStatus::Cancelled);
    }

    #[tokio::test]
    async fn stop_for_exit_persists_terminal_entry_written_after_take() {
        let (_dir, manager) = temp_manager();
        let controller = Arc::new(TestController::default());
        let driver_controller = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || runtime_keepalive(driver_controller.clone())),
                resume_factory: None,
            }),
        );
        let id = manager
            .spawn(SessionConfig::new("review", "fake"))
            .await
            .unwrap();
        let output = text("finished");
        {
            let mut inner = manager.inner.lock().unwrap();
            let entry = inner.sessions.get_mut(&id).unwrap();
            entry.state.status = SessionStatus::Done;
            entry.state.output = Some(output.clone());
            entry.live = None;
        }
        let path = state_path(&manager.base_dir, &id);
        let before: SessionState =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(before.status, SessionStatus::Running);
        assert!(before.output.is_none());

        manager.stop_for_exit().await;

        let after: SessionState =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after.status, SessionStatus::Done);
        assert_eq!(
            after
                .output
                .expect("done state keeps its output")
                .value
                .to_string(),
            output.value.to_string()
        );
    }

    #[tokio::test]
    async fn manager_list_prunes_dead_entries_and_starts_new_managers_stopping() {
        let dir = tempfile::tempdir().unwrap();
        let list = Mutex::new(SessionManagerList::new());
        {
            let first = SessionManager::new_in_list(default_session_dir(dir.path()), &list);
            drop(first);
            let second = SessionManager::new_in_list(default_session_dir(dir.path()), &list);
            assert_eq!(list.lock().unwrap().managers.len(), 1);
            drop(second);
        }
        {
            let mut guard = list.lock().unwrap();
            assert!(guard.begin_stop().is_empty());
            assert!(guard.stopping);
        }
        let manager = SessionManager::new_in_list(default_session_dir(dir.path()), &list);
        assert!(manager.stopping_for_exit());
        let err = manager
            .spawn(SessionConfig::new("s", "fake"))
            .await
            .expect_err("a manager created after the stop must refuse sessions");
        assert!(err.contains("stopping for exit"), "{err}");
    }

    struct HangingController;

    #[async_trait]
    impl SessionController for HangingController {
        async fn request_cancel(&self) -> Result<(), String> {
            Ok(())
        }

        async fn force_kill(&self) -> Result<(), String> {
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    struct GatedKillController {
        started: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Notify>,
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

    #[tokio::test]
    async fn session_stop_with_used_up_limit_still_starts_the_kill() {
        let dir = tempfile::tempdir().unwrap();
        let stop = SessionStop::new();
        let base = default_session_dir(dir.path());
        let manager = Arc::new(SessionManager::new_in_list(base, &stop.list));
        let controller = Arc::new(TestController::default());
        let driver_controller = controller.clone();
        manager.register_driver(
            "fake",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || runtime_keepalive(driver_controller.clone())),
                resume_factory: None,
            }),
        );
        let _id = manager
            .spawn(SessionConfig::new("review", "fake"))
            .await
            .unwrap();

        let _clean = stop.stop(Duration::ZERO).await;
        assert_eq!(
            controller.kill_requests.load(Ordering::SeqCst),
            1,
            "the kill must still be started when the limit is already used up"
        );
    }

    #[tokio::test]
    async fn ended_session_state_is_written_before_a_hanging_kill_returns() {
        let dir = tempfile::tempdir().unwrap();
        let stop = SessionStop::new();
        let base = default_session_dir(dir.path());
        let manager = Arc::new(SessionManager::new_in_list(base.clone(), &stop.list));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let hung_controller = Arc::new(GatedKillController {
            started: started_tx,
            release: release.clone(),
        });
        let factory_controller = hung_controller.clone();
        manager.register_driver(
            "gated",
            Arc::new(ScriptedDriver {
                factory: Arc::new(move || {
                    let (tx, rx) = mpsc::unbounded_channel::<SessionDriverEvent>();
                    tokio::spawn(async move {
                        let _tx = tx;
                        std::future::pending::<()>().await;
                    });
                    SessionRuntimeHandle {
                        external_session_id: None,
                        process_id: None,
                        events: rx,
                        controller: factory_controller.clone(),
                    }
                }),
                resume_factory: None,
            }),
        );
        manager.register_driver(
            "ok",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| runtime_keepalive(Arc::new(TestController::default()))),
                resume_factory: None,
            }),
        );
        let _hung = manager
            .spawn(SessionConfig::new("review", "gated"))
            .await
            .unwrap();
        let done_id = manager
            .spawn(SessionConfig::new("review", "ok"))
            .await
            .unwrap();
        let output = text("finished");
        let expected = output.value.to_string();
        {
            let mut inner = manager.inner.lock().unwrap();
            let entry = inner.sessions.get_mut(&done_id).unwrap();
            entry.state.status = SessionStatus::Done;
            entry.state.output = Some(output);
            entry.live = None;
        }
        let done_path = state_path(&base, &done_id);

        let stop_task = tokio::spawn(async move { stop.stop(Duration::from_secs(10)).await });
        tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
            .await
            .expect("the hanging kill must start")
            .expect("kill signal sent");
        assert!(
            !stop_task.is_finished(),
            "the stop must still be waiting on the hanging kill"
        );

        let after: SessionState =
            serde_json::from_str(&fs::read_to_string(&done_path).unwrap()).unwrap();
        assert_eq!(after.status, SessionStatus::Done);
        assert_eq!(
            after.output.expect("done output kept").value.to_string(),
            expected
        );

        release.notify_one();
        let clean = stop_task.await.expect("stop task join");
        assert!(clean, "the released kill makes the stop clean");
    }

    #[tokio::test]
    async fn session_stop_writes_state_inside_limit_when_kill_hangs() {
        let dir = tempfile::tempdir().unwrap();
        let stop = SessionStop::new();
        let base = default_session_dir(dir.path());
        let manager = Arc::new(SessionManager::new_in_list(base.clone(), &stop.list));
        manager.register_driver(
            "hanging",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| {
                    let (tx, rx) = mpsc::unbounded_channel::<SessionDriverEvent>();
                    tokio::spawn(async move {
                        let _tx = tx;
                        std::future::pending::<()>().await;
                    });
                    SessionRuntimeHandle {
                        external_session_id: None,
                        process_id: None,
                        events: rx,
                        controller: Arc::new(HangingController),
                    }
                }),
                resume_factory: None,
            }),
        );
        manager.register_driver(
            "ok",
            Arc::new(ScriptedDriver {
                factory: Arc::new(|| runtime_keepalive(Arc::new(TestController::default()))),
                resume_factory: None,
            }),
        );
        let _hung = manager
            .spawn(SessionConfig::new("review", "hanging"))
            .await
            .unwrap();
        let done_id = manager
            .spawn(SessionConfig::new("review", "ok"))
            .await
            .unwrap();
        let output = text("finished");
        let expected = output.value.to_string();
        {
            let mut inner = manager.inner.lock().unwrap();
            let entry = inner.sessions.get_mut(&done_id).unwrap();
            entry.state.status = SessionStatus::Done;
            entry.state.output = Some(output);
            entry.live = None;
        }
        let done_path = state_path(&base, &done_id);
        let before: SessionState =
            serde_json::from_str(&fs::read_to_string(&done_path).unwrap()).unwrap();
        assert_eq!(before.status, SessionStatus::Running);

        let clean = tokio::time::timeout(
            Duration::from_secs(3),
            stop.stop(Duration::from_millis(200)),
        )
        .await
        .expect("stop must return despite a hanging kill");
        assert!(!clean, "a hanging kill is not a clean stop");

        let after: SessionState =
            serde_json::from_str(&fs::read_to_string(&done_path).unwrap()).unwrap();
        assert_eq!(after.status, SessionStatus::Done);
        assert_eq!(
            after.output.expect("done output kept").value.to_string(),
            expected
        );
    }

    struct ResumeGateDriver {
        entered: mpsc::UnboundedSender<()>,
        release: Arc<Notify>,
        calls: AtomicUsize,
        controllers: Arc<Mutex<Vec<Arc<TestController>>>>,
    }

    #[async_trait]
    impl SessionDriver for ResumeGateDriver {
        async fn start(
            &self,
            _session_id: &str,
            _config: &SessionConfig,
        ) -> Result<SessionRuntimeHandle, String> {
            Err("start is unused".to_string())
        }

        async fn resume(
            &self,
            _state: &SessionState,
        ) -> Result<Option<SessionRuntimeHandle>, String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = self.entered.send(());
                self.release.notified().await;
            }
            let controller = Arc::new(TestController::default());
            self.controllers.lock().unwrap().push(controller.clone());
            Ok(Some(runtime_keepalive(controller)))
        }
    }

    #[tokio::test]
    async fn stop_during_resume_reaches_already_resumed_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let stop = SessionStop::new();
        let base = default_session_dir(dir.path());
        let manager = Arc::new(SessionManager::new_in_list(base, &stop.list));
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let controllers = Arc::new(Mutex::new(Vec::new()));
        manager.register_driver(
            "fake",
            Arc::new(ResumeGateDriver {
                entered: entered_tx,
                release: release.clone(),
                calls: AtomicUsize::new(0),
                controllers: controllers.clone(),
            }),
        );
        for id in ["s1", "s2"] {
            let mut state = SessionState::new(id.to_string(), SessionConfig::new("review", "fake"));
            state.status = SessionStatus::Running;
            state.updated_at = Utc::now();
            manager.persist_state(&state).unwrap();
        }

        let resume_manager = manager.clone();
        let resume_task = tokio::spawn(async move { resume_manager.resume_all().await });
        tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
            .await
            .expect("the second resume must begin")
            .expect("driver entered");

        let clean = stop.stop(Duration::from_secs(5)).await;
        assert!(clean, "the already resumed session must stop cleanly");
        assert_eq!(
            controllers.lock().unwrap()[0]
                .kill_requests
                .load(Ordering::SeqCst),
            1,
            "stop during resume must reach the session already resumed"
        );

        release.notify_one();
        let resumed = tokio::time::timeout(Duration::from_secs(3), resume_task)
            .await
            .expect("resume must return")
            .expect("resume join");
        assert_eq!(resumed.len(), 1, "only the first session had resumed");
        assert_eq!(
            controllers.lock().unwrap()[1]
                .kill_requests
                .load(Ordering::SeqCst),
            1,
            "a late handle after stop must be killed"
        );
    }
}
