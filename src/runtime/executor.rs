// FORGE task executor
// Walks the AST, evaluates expressions, dispatches on confidence predicates,
// calls LLM providers. See issue #9.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::ast::*;
use crate::builtins;
use crate::llm::registry::ProviderRegistry;
use crate::llm::{AnswerConfidence, CompletionRequest};
use crate::runtime::agent::{AgentContext, AgentSignal, EmittedEvent};
use crate::runtime::command_manager::{run_foreground, ForegroundError, SharedCommandManager};
use crate::runtime::confidence::{combine_confidence, min_confidence, ConfidentValue, Value};
use crate::runtime::instance_registry::{
    detached_terminal, InstanceInfo, InstanceRegistry, InstanceStatus, ProcessState,
    SharedInstanceRegistry,
};
use crate::runtime::sandbox::WorkDir;
use crate::runtime::session_manager::{
    SessionConfig, SessionEvent, SessionListener, SessionManager, SessionRunContext,
    SessionRunError, SessionStop, SharedSessionManager, SESSION_MANAGER_STOPPING,
};
use crate::runtime::system::SystemShutdownHandle;
use crate::runtime::task_owner::{spawn_refused, InstanceCleanupGuard, RunOwner, SPAWN_REFUSED};
use crate::runtime::timer_engine::TimerEngine;
use crate::runtime::verification::{RiskClass, VerificationResult, VerificationStatus};
use crate::tracer::{AgentIdentity, LLMResponseInfo, Tracer};

/// Default token estimate for `recall "query"`; `knowledge.query` and
/// `knowledge.open` take the caller's `max_tokens` instead. All share
/// `KnowledgeStore` retrieval.
const DEFAULT_RECALL_TOKEN_BUDGET: usize = 2000;

// ── Errors ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, thiserror::Error)]
pub enum RuntimeError {
    #[error("undefined variable: {name}")]
    UndefinedVariable { name: String },

    #[error("unknown function `{name}`")]
    UnknownFunction { name: String },

    #[error("max_agents limit ({0}) reached")]
    MaxAgents(usize),

    #[error("unknown method `{name}`")]
    UnknownMethod { name: String },

    #[error("type error: expected {expected}, got {got}")]
    TypeError { expected: String, got: String },

    #[error("no fn main entry point — add a fn main block")]
    NoMainFunction,

    #[error("not callable: {name}")]
    NotCallable { name: String },

    #[error("{0}")]
    CallArgumentError(String),

    #[error("call depth limit of {limit} exceeded: function '{function}'{location}")]
    CallDepthExceeded {
        function: String,
        limit: usize,
        location: String,
    },

    #[error("division by zero")]
    DivisionByZero,

    #[error("index out of bounds: {index} (length {len})")]
    IndexOutOfBounds { index: usize, len: usize },

    #[error("LLM error: {0}")]
    LLMError(String),

    #[error("not yet implemented: {0}")]
    Unsupported(String),

    #[error("flow error: {0}")]
    FlowError(String),

    #[error("pool error: {0}")]
    PoolError(String),

    #[error(
        "warden '{warden}': agent '{agent}' failed {retries} times within {window}; escalated"
    )]
    RetryLimitExceeded {
        warden: String,
        agent: String,
        retries: u64,
        window: String,
    },

    #[error(
        "budget exceeded: spent ${} of ${}",
        crate::llm::cost_tracker::format_usd(*spent),
        crate::llm::cost_tracker::format_usd(*budget)
    )]
    BudgetExceeded { spent: f32, budget: f32 },

    #[error(
        "inbox overflow (InboxOverflow): event '{event}' could not be delivered to agent '{target}'{}: inbox capacity {capacity} exceeded; partial delivery: {delivered} received the event, {not_delivered} did not receive the event",
        instance.as_ref().map(|id| format!(" (instance {id})")).unwrap_or_default()
    )]
    InboxOverflow {
        event: String,
        target: String,
        instance: Option<uuid::Uuid>,
        capacity: usize,
        delivered: usize,
        not_delivered: usize,
    },

    #[error("storage error for key '{key}': {message}")]
    Storage { key: String, message: String },

    #[error("agent '{agent}': a second live instance cannot share stored state")]
    DuplicateAgentState { agent: String },

    /// A handler exceeded its timeout (#679). Typed so the supervisor
    /// classifies the failure as `Timeout` even when it observes the agent's
    /// exit before the queued `Timeout` signal, instead of reading it as a
    /// crash. The message matches the text this error carried as
    /// `Unsupported`.
    #[error("agent '{agent}' handler '{handler}' timed out after {seconds}s")]
    HandlerTimeout {
        agent: String,
        handler: String,
        seconds: u64,
    },

    /// A supervised agent's own `if stuck` recovery failed or exceeded the
    /// handler limit (#692). Classified as `Stuck`, never `Crash`.
    #[error("agent '{agent}' stuck recovery failed: {detail}")]
    StuckRecoveryFailed { agent: String, detail: String },

    // Control flow — not a real error, used to propagate `give` values
    #[error("give signal (internal)")]
    GiveSignal(ConfidentValue, Option<u16>, Option<String>),

    // Control flow — not a real error, used to signal graceful agent retirement
    #[error("retire signal (internal)")]
    RetireSignal,

    // Control flow — raised by the `exit(code)` capability in one-shot CLI clients
    // to propagate a process exit code. See issue #258 (part of epic #249).
    // The generated CLI dispatch (src/build.rs) catches this and calls
    // std::process::exit(code) without printing — the handler has already
    // emitted any user-facing message via `say`.
    #[error("proc.exit({0})")]
    Exit(i32),
}

/// A fatal state error ends supervision or a detached child: shared state
/// could not be read or written, or two live instances claimed the same
/// declaration (#601, #615).
pub fn is_fatal_state_error(err: &RuntimeError) -> bool {
    matches!(
        err,
        RuntimeError::Storage { .. } | RuntimeError::DuplicateAgentState { .. }
    )
}

/// Result from executing an endpoint, including optional response metadata.
#[derive(Debug, Clone)]
pub struct EndpointResult {
    pub value: ConfidentValue,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    /// Content-type inferred from the endpoint's return type annotation.
    pub default_content_type: Option<String>,
}

// ── Environment (scope stack) ─────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct Env {
    scopes: Vec<HashMap<String, ConfidentValue>>,
}

impl Env {
    pub(crate) fn new() -> Self {
        Self {
            scopes: vec![HashMap::new()],
        }
    }

    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub(crate) fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub(crate) fn bind(&mut self, name: &str, value: ConfidentValue) {
        // If the variable already exists in an outer scope, update it there
        // (reassignment semantics). Otherwise, create in the current scope.
        for scope in self.scopes.iter_mut().rev() {
            if scope.contains_key(name) {
                scope.insert(name.to_string(), value);
                return;
            }
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), value);
        }
    }

    pub(crate) fn lookup(&self, name: &str) -> Result<&ConfidentValue, RuntimeError> {
        for scope in self.scopes.iter().rev() {
            if let Some(val) = scope.get(name) {
                return Ok(val);
            }
        }
        Err(RuntimeError::UndefinedVariable {
            name: name.to_string(),
        })
    }

    fn top_scope_bindings(&self) -> HashMap<String, ConfidentValue> {
        self.scopes.last().cloned().unwrap_or_default()
    }
}

// ── Task Executor ─────────────────────────────────────────────────────────────

/// How long a `fn main` run waits between checks of the detached registry
/// (#623), the same order as the system monitor's poll.
const DETACHED_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Bound on awaiting aborted descendants, as `SystemRuntime::stop_system_work`
/// uses when it stops a system's detached children.
const DETACHED_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// A run future the stop ends (#643): `Ok(())` means it returned before the
/// deadline; a `JoinError` (for example an aborted system task) is not clean.
pub type RunFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), tokio::task::JoinError>> + Send + 'a>>;

/// One owner, registry and bus that a program stop seals and awaits (#643).
#[derive(Clone)]
pub struct ProgramOwner {
    pub owner: RunOwner,
    pub registry: SharedInstanceRegistry,
    pub bus: Option<crate::runtime::event_bus::SharedEventBus>,
}

/// Everything a program stop ends (#643): owners, command managers, an
/// optional running system, and optionally the session managers.
#[derive(Clone, Default)]
pub struct ProgramStop {
    pub owners: Vec<ProgramOwner>,
    pub commands: Vec<SharedCommandManager>,
    pub system: Option<SystemShutdownHandle>,
    /// Stop every session manager in the process-wide list (#803).
    pub sessions: bool,
}

/// End a program's work from outside within one limit (#643): seal every
/// owner, end the run future (dropped for `fn main`, awaited for a system),
/// shut down the command managers, await the owners and stop the sessions.
/// True when the future returned before the deadline, no owner has outstanding
/// work and the sessions stopped. Calling it twice, before the run began or
/// after it ended, is harmless.
pub async fn stop_program_work<'a>(
    stop: &ProgramStop,
    within: std::time::Duration,
    run: &mut Option<RunFuture<'a>>,
) -> bool {
    stop_program_work_count(stop, within, run).await.0
}

/// As `stop_program_work`, also returning how much owner work was left
/// outstanding, as `RunOwner::stop` counts it.
async fn stop_program_work_count<'a>(
    stop: &ProgramStop,
    within: std::time::Duration,
    run: &mut Option<RunFuture<'a>>,
) -> (bool, usize) {
    let deadline = tokio::time::Instant::now() + within;
    let mut clean = true;
    let mut outstanding = vec![0usize; stop.owners.len()];
    for owner in &stop.owners {
        owner.owner.seal();
    }
    // Begin the session stop together with the system stop under the same
    // deadline: an awaited system must not leave the sessions no time (#904).
    let session_stop = if stop.sessions {
        Some(tokio::spawn(async move {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            SessionStop::global().stop(remaining).await
        }))
    } else {
        None
    };
    if let Some(system) = stop.system.as_ref() {
        system.request_stop(deadline);
        if let Some(future) = run.take() {
            match tokio::time::timeout_at(deadline, future).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => clean = false,
            }
        }
    } else if let Some(future) = run.take() {
        drop(future);
    }
    for manager in &stop.commands {
        manager
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_all();
    }
    // Stop the sessions and the owners concurrently within the same deadline:
    // a slow session stop must not starve owner cleanup. An inherited
    // worktree's last lease goes when its session ends and schedules a removal
    // task under an owner, which is awaited again below (#904).
    let mut owner_stops = tokio::task::JoinSet::new();
    for (index, owner) in stop.owners.iter().cloned().enumerate() {
        owner_stops.spawn(async move {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let count = owner
                .owner
                .stop(&owner.registry, owner.bus.as_ref(), remaining)
                .await;
            (index, count)
        });
    }
    let session_stop = async move {
        match session_stop {
            Some(handle) => match handle.await {
                Ok(clean) => clean,
                Err(error) => {
                    eprintln!("session stop task failed: {}", error);
                    false
                }
            },
            None => true,
        }
    };
    let drain_owners = async {
        while let Some(joined) = owner_stops.join_next().await {
            match joined {
                Ok((index, count)) => outstanding[index] = count,
                Err(error) => {
                    eprintln!("owner stop task failed: {}", error);
                    clean = false;
                }
            }
        }
    };
    let (sessions_clean, ()) = tokio::join!(session_stop, drain_owners);
    if !sessions_clean {
        clean = false;
    }
    if stop.sessions {
        // A session that ended may have released the last worktree lease and
        // scheduled its removal under an owner whose first stop returned
        // earlier. Re-stop each owner with what is left of the limit; the
        // latest count replaces the first so finished work is not counted
        // twice.
        for (index, owner) in stop.owners.iter().enumerate() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            outstanding[index] = owner
                .owner
                .stop(&owner.registry, owner.bus.as_ref(), remaining)
                .await;
        }
    }
    let outstanding_total: usize = outstanding.iter().sum();
    if outstanding_total > 0 {
        clean = false;
    }
    (clean, outstanding_total)
}

/// The refusal returned by a closed flow-wave publish gate (#741, #777).
const PUBLISH_REFUSED: &str = "publish refused: the flow stage has ended";

/// Closes a flow wave's publishing (#741): the gates live in the stage task's
/// `ACTIVE_PUBLISH_GATES` scope. The lock orders a publish that has begun with
/// the close, so a close waits for it and nothing publishes after.
struct PublishGate {
    closed: Mutex<bool>,
}

impl PublishGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: Mutex::new(false),
        })
    }

    fn lock_open(&self) -> Result<std::sync::MutexGuard<'_, bool>, RuntimeError> {
        let guard = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return Err(RuntimeError::FlowError(PUBLISH_REFUSED.to_string()));
        }
        Ok(guard)
    }

    fn close(&self) {
        *self.closed.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
}

/// Closes a wave's publish gate on every exit: success, error, an early
/// terminal return, cancellation or panic.
struct PublishGateGuard(Arc<PublishGate>);

impl Drop for PublishGateGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

tokio::task_local! {
    /// Gates of the wave whose stage is running in this task (#741). It also
    /// covers work a stage starts inline in its own task, such as a child of
    /// an endpoint flow; a detached agent runs in a new task without this scope.
    static ACTIVE_PUBLISH_GATES: Vec<Arc<PublishGate>>;
}

/// Refuses if any gate of the current stage scope has closed (#741). Each
/// guard is dropped at once: the caller only checks and publishes nothing.
fn check_publish_gates() -> Result<(), RuntimeError> {
    ACTIVE_PUBLISH_GATES
        .try_with(|gates| {
            for gate in gates {
                drop(gate.lock_open()?);
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

/// Stack headroom kept below a polled FORGE expression before stacker switches
/// to a fresh segment. Measured stack use per recursive call level is ~500 KiB
/// in a debug build and ~62 KiB in release, so 2 MiB leaves almost four debug
/// levels of growth headroom between checks.
const STACK_RED_ZONE: usize = 2 * 1024 * 1024;
/// Size of the stack segment allocated when the red zone is reached.
const STACK_SEGMENT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of active FORGE function calls (pure, task, flow, fn) in
/// one call chain. Entry points (run, endpoint request, agent handler) start
/// at depth zero; every call in the chain counts one.
pub const MAX_CALL_DEPTH: usize = 500;

/// Polls its inner future inside `stacker::maybe_grow`, so deep FORGE calls and
/// nested expressions grow the stack on demand. Pinning is structural: the
/// wrapper is boxed before polling and never moves its inner future.
struct GrowStack<F>(F);

impl<F: std::future::Future> std::future::Future for GrowStack<F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // SAFETY: `GrowStack` is pinned in a `Box` by `eval_expr`; the inner
        // future is not moved by this projection.
        let this = unsafe { self.get_unchecked_mut() };
        let future = unsafe { std::pin::Pin::new_unchecked(&mut this.0) };
        stacker::maybe_grow(STACK_RED_ZONE, STACK_SEGMENT_BYTES, || future.poll(cx))
    }
}

struct CallDepthGuard<'a> {
    depth: &'a AtomicUsize,
}

impl Drop for CallDepthGuard<'_> {
    fn drop(&mut self) {
        self.depth.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The observable record of one `forge run` (#550): the shared `say` buffer,
/// the stdout echo flag and the run's cost tracker. `TaskExecutor::run` hands
/// it to a system's runtime so its agents write into the same record as
/// `fn main` and spawned children instead of private buffers.
#[derive(Clone)]
pub struct RunRecord {
    pub output: Arc<Mutex<Vec<String>>>,
    pub stdout_echo: bool,
    pub cost_tracker: Option<crate::llm::cost_tracker::CostTracker>,
}

/// Open the default session manager only when its directory already exists on
/// disk (#601). Returns `None` without creating anything when the directory is
/// absent.
pub fn open_default_sessions_if_present(tracer: Option<Tracer>) -> Option<SharedSessionManager> {
    let root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let sessions_dir = crate::runtime::session_manager::default_session_dir(&root);
    if !sessions_dir.exists() {
        return None;
    }
    Some(crate::runtime::session_manager::new_shared_default_session_manager(tracer))
}

/// Resume stored sessions under the run's context (#617, #753). Kept separate
/// from opening so a stop during resume still sees the manager in the
/// process-wide list (#643).
pub async fn resume_default_sessions(manager: &SharedSessionManager, context: SessionRunContext) {
    let _ = manager.resume_all_with_context(context).await;
}

/// Stop live session processes before the process leaves through `exit` (#763,
/// #803). `process::exit` runs no destructors, so `kill_on_drop` never fires;
/// every manager created in this process is stopped, stored state and worktrees
/// stay as they were for a later resume.
pub async fn stop_sessions_for_exit() {
    crate::runtime::session_manager::stop_all_for_exit().await;
}

pub struct TaskExecutor {
    program: Program,
    providers: Arc<ProviderRegistry>,
    tracer: Option<Tracer>,
    task_map: HashMap<String, TaskDecl>,
    pure_map: HashMap<String, PureDecl>,
    flow_map: HashMap<String, FlowDecl>,
    pool_map: HashMap<String, PoolDecl>,
    endpoint_map: HashMap<String, EndpointDecl>,
    output: Arc<Mutex<Vec<String>>>,
    /// Echo `say` lines to stdout (default true). `forge run --json` turns this
    /// off so the JSON envelope is the only thing on stdout (#475).
    stdout_echo: bool,
    /// Accumulates LLM cost for a single `forge run` (#475). Shared with
    /// spawned children so the envelope's `cost` covers the whole run.
    cost_tracker: Option<crate::llm::cost_tracker::CostTracker>,
    agent_context: Option<Arc<Mutex<AgentContext>>>,
    timer_engine: Option<Arc<Mutex<TimerEngine>>>,
    storage: Option<crate::runtime::storage::SharedStorage>,
    instance_registry: Option<crate::runtime::instance_registry::SharedInstanceRegistry>,
    event_bus: Option<crate::runtime::event_bus::SharedEventBus>,
    agent_name: Option<String>,
    memory_persistent: bool,
    config: Option<crate::config::ForgeConfig>,
    /// Per-agent event inbox capacity (#607), inherited by spawned agents even
    /// when this executor has no config (children of an agent).
    inbox_capacity: usize,
    /// First `InboxOverflow` this executor tree returned from emit (#607).
    /// Shared by clones so a flow or stage that drops the error still reports
    /// it at `run` or `exec_endpoint`; endpoints start from a fresh latch.
    emit_overflow: Arc<OnceLock<RuntimeError>>,
    /// Standalone knowledge store for endpoint/webhook context (no agent required).
    knowledge_store: Option<Arc<Mutex<crate::runtime::knowledge_store::KnowledgeStore>>>,
    /// Skill executor for LLM-mediated skill bridge (issue #40).
    skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    /// Embedding provider for data.embed/data.search (issue #50).
    embedding_provider: Option<crate::llm::BoxedEmbeddingProvider>,
    /// Vector index for semantic search (issue #50).
    vector_index: Option<crate::runtime::vector_index::SharedVectorIndex>,
    /// Command manager for background process lifecycle (issue #162).
    command_manager: Option<SharedCommandManager>,
    /// Session manager for long-running external agent sessions (issue #190).
    session_manager: Option<SharedSessionManager>,
    /// Lazily built default session manager (#601): constructing it eagerly
    /// created `.forge-data/sessions` even when a run never used sessions.
    lazy_session_manager: Arc<OnceLock<SharedSessionManager>>,
    /// Warden signal to attach when the lazy session manager is created.
    session_warden_signal: Option<tokio::sync::mpsc::Sender<AgentSignal>>,
    /// Owner of this run's work (#639): every spawn the executor admits is
    /// registered, owned and tracked through it.
    run_owner: Option<RunOwner>,
    /// External stop request for a system run (#643).
    system_shutdown: SystemShutdownHandle,
    /// The agent instance on whose behalf this executor runs (#692). Seeded
    /// from a scoped tracer or explicitly set by `AgentProcess`. Session
    /// warden signals name it as origin.
    identity: Option<AgentIdentity>,
    /// Working directory override for sandbox isolation (issue #194). A
    /// worktree directory carries its lease (#904).
    working_dir: Option<WorkDir>,
    /// Correlation driver for inbound event routing (issue #334).
    correlation_driver: Option<crate::runtime::correlation_driver::CorrelationDriver>,
    /// Agent lifecycle helper for rehydrate-before-publish (issues #333/#334).
    agent_lifecycle: Option<Arc<crate::runtime::agent_lifecycle::AgentLifecycle>>,
    /// Type registry built from the program's `type` declarations, used by
    /// structured-data intrinsics like `toml.parse` / `json.parse` (#380).
    /// Behind an Arc because TaskExecutor is cloned into every async future
    /// that dispatches work; keeping the field pointer-sized matters for
    /// the combined state-machine footprint on small-stack platforms.
    type_registry: Arc<crate::runtime::type_registry::TypeRegistry>,
    /// Active FORGE call depth of this executor's call chain (#821). Clones
    /// snapshot the current depth for child work (flow stages); a fresh run,
    /// request or agent handler starts from zero.
    call_depth: Arc<AtomicUsize>,
    /// Source files used to report call-site line/column on runtime errors,
    /// handed on unchanged everywhere (see [`TaskExecutor::with_sources`]).
    /// One file has an empty name; bases are cumulative with a one-byte
    /// `"\n"` separator, computed at lookup.
    sources: Option<SourceFiles>,
}

/// The source files of a program: `(name, text)` per file, in parse order.
/// Spans are cumulative with a one-byte `"\n"` separator between files —
/// the same layout `compose::merge_programs_with_bases` reparses at.
pub type SourceFiles = Arc<[(Arc<str>, Arc<str>)]>;

impl Clone for TaskExecutor {
    fn clone(&self) -> Self {
        Self {
            program: self.program.clone(),
            providers: self.providers.clone(),
            tracer: self.tracer.clone(),
            task_map: self.task_map.clone(),
            pure_map: self.pure_map.clone(),
            flow_map: self.flow_map.clone(),
            pool_map: self.pool_map.clone(),
            endpoint_map: self.endpoint_map.clone(),
            output: self.output.clone(),
            stdout_echo: self.stdout_echo,
            cost_tracker: self.cost_tracker.clone(),
            agent_context: self.agent_context.clone(),
            timer_engine: self.timer_engine.clone(),
            storage: self.storage.clone(),
            instance_registry: self.instance_registry.clone(),
            event_bus: self.event_bus.clone(),
            agent_name: self.agent_name.clone(),
            memory_persistent: self.memory_persistent,
            config: self.config.clone(),
            inbox_capacity: self.inbox_capacity,
            emit_overflow: self.emit_overflow.clone(),
            knowledge_store: self.knowledge_store.clone(),
            skill_executor: self.skill_executor.clone(),
            embedding_provider: self.embedding_provider.clone(),
            vector_index: self.vector_index.clone(),
            command_manager: self.command_manager.clone(),
            session_manager: self.session_manager.clone(),
            lazy_session_manager: self.lazy_session_manager.clone(),
            session_warden_signal: self.session_warden_signal.clone(),
            run_owner: self.run_owner.clone(),
            system_shutdown: self.system_shutdown.clone(),
            identity: self.identity.clone(),
            working_dir: self.working_dir.clone(),
            correlation_driver: self.correlation_driver.clone(),
            agent_lifecycle: self.agent_lifecycle.clone(),
            type_registry: self.type_registry.clone(),
            call_depth: Arc::new(AtomicUsize::new(self.call_depth.load(Ordering::Relaxed))),
            sources: self.sources.clone(),
        }
    }
}

/// Accounts one paid `data.search` embedding call exactly once; `Drop` settles
/// a call cancelled while waiting for the index lock with confidence 0.0.
struct SearchAccounting<'a> {
    executor: &'a TaskExecutor,
    request_id: &'a str,
    provider: &'a str,
    model: &'a str,
    tokens_in: u32,
    cost_usd: f32,
    settled: bool,
}

impl SearchAccounting<'_> {
    fn settle(mut self, confidence: f32) -> Result<(), RuntimeError> {
        self.settled = true;
        self.record(confidence)
    }

    fn record(&self, confidence: f32) -> Result<(), RuntimeError> {
        if let Some(ref tracer) = self.executor.tracer {
            tracer.llm_response(&LLMResponseInfo {
                request_id: self.request_id,
                operation: "search",
                provider: self.provider,
                model: self.model,
                tokens_in: self.tokens_in,
                tokens_out: 0,
                cost_usd: self.cost_usd,
                confidence: AnswerConfidence::measured(confidence),
                agent_name: self.executor.agent_name.as_deref(),
                phase: None,
            });
        }
        self.executor.track_usage(self.tokens_in, 0, self.cost_usd)
    }
}

impl Drop for SearchAccounting<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.record(0.0);
        }
    }
}

/// `line <l>, column <c>` of byte offset `offset` within `text`.
fn line_column(text: &str, offset: usize) -> String {
    let mut end = offset.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &text[..end];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .map(|s| s.chars().count())
        .unwrap_or(0)
        + 1;
    format!("line {line}, column {column}")
}

impl TaskExecutor {
    pub fn new(program: Program, providers: Arc<ProviderRegistry>, tracer: Option<Tracer>) -> Self {
        let mut task_map = HashMap::new();
        let mut pure_map = HashMap::new();
        let mut flow_map = HashMap::new();
        let mut pool_map = HashMap::new();
        let mut endpoint_map = HashMap::new();

        for item in &program.items {
            match &item.node {
                TopLevel::Task(t) => {
                    task_map.insert(t.name.node.clone(), t.clone());
                }
                TopLevel::Pure(p) => {
                    pure_map.insert(p.name.node.clone(), p.clone());
                }
                TopLevel::Flow(f) => {
                    flow_map.insert(f.name.node.clone(), f.clone());
                }
                TopLevel::Pool(pl) => {
                    pool_map.insert(pl.name.node.clone(), pl.clone());
                }
                TopLevel::Endpoint(e) => {
                    endpoint_map.insert(e.name.node.clone(), e.clone());
                }
                _ => {}
            }
        }

        let type_registry = Arc::new(crate::runtime::type_registry::TypeRegistry::from_program(
            &program,
        ));
        let identity = tracer.as_ref().and_then(|t| t.identity()).cloned();

        Self {
            program,
            providers,
            tracer: tracer.clone(),
            task_map,
            pure_map,
            flow_map,
            pool_map,
            endpoint_map,
            output: Arc::new(Mutex::new(Vec::new())),
            stdout_echo: true,
            cost_tracker: None,
            agent_context: None,
            timer_engine: None,
            storage: None,
            instance_registry: None,
            event_bus: None,
            agent_name: None,
            memory_persistent: false,
            config: None,
            inbox_capacity: crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY,
            emit_overflow: Arc::new(OnceLock::new()),
            knowledge_store: None,
            skill_executor: None,
            embedding_provider: None,
            vector_index: None,
            command_manager: None,
            session_manager: None,
            lazy_session_manager: Arc::new(OnceLock::new()),
            session_warden_signal: None,
            run_owner: None,
            system_shutdown: SystemShutdownHandle::new(),
            identity,
            working_dir: None,
            correlation_driver: None,
            agent_lifecycle: None,
            type_registry,
            call_depth: Arc::new(AtomicUsize::new(0)),
            sources: None,
        }
    }

    /// Dispatch the built-in capabilities that are not LLM/skill/data calls
    /// (`file.read`, `file.write`, `toml.parse`, `json.parse`,
    /// `text.to_number`, `text.replace`). Called via `Box::pin` from
    /// `eval_expr`, so this helper's async state machine (including the
    /// arg-eval loop) lives on the heap and contributes only a fat
    /// pointer's worth of state to eval_expr's combined state machine.
    /// The separation is load-bearing — inlining the arg-eval loop and
    /// dispatch back into eval_expr overflowed the Windows 1 MiB default
    /// stack on the wiki docgen flow.
    #[inline(never)]
    async fn dispatch_builtin<'a>(
        &'a self,
        ns: &'a str,
        method: &'a str,
        args: &'a [Spanned<CallArg>],
        env: &'a mut Env,
    ) -> Result<ConfidentValue, RuntimeError> {
        let mut arg_vals = Vec::with_capacity(args.len());
        for arg in args {
            arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
        }
        let (result, pure) = match (ns, method) {
            ("file", "read") => {
                let path_s = builtin_text_arg(&arg_vals, 0);
                let path = self.resolve_path(std::path::Path::new(path_s.as_ref()));
                match std::fs::read_to_string(&path) {
                    Ok(content) => (ConfidentValue::deterministic(Value::Text(content)), false),
                    Err(e) => (
                        ConfidentValue::from_io_error(format!("file.read('{path_s}'): {e}")),
                        false,
                    ),
                }
            }
            // file.write(path, content) -> Text — write UTF-8 content to a
            // file at `path` (#438). Creates parent directories
            // automatically. Returns deterministic "ok" on success so
            // callers can verify with `when x == "ok"`; on failure returns
            // zero-confidence Text carrying the OS error, mirroring the
            // `file.read` / `skill.*` contract so `when sure / else` routes
            // the failure. Server-only (see boundary_checker.rs).
            ("file", "write") => {
                let path_s = builtin_text_arg(&arg_vals, 0);
                let content = builtin_text_arg(&arg_vals, 1);
                if path_s.is_empty() {
                    (
                        ConfidentValue::from_io_error(
                            "file.write: empty path argument".to_string(),
                        ),
                        false,
                    )
                } else {
                    let path = self.resolve_path(std::path::Path::new(path_s.as_ref()));
                    let result = match path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(std::fs::create_dir_all)
                    {
                        Some(Err(e)) => ConfidentValue::from_io_error(format!(
                            "file.write('{path_s}'): cannot create parent dir: {e}"
                        )),
                        _ => match std::fs::write(&path, content.as_bytes()) {
                            Ok(()) => ConfidentValue::deterministic(Value::Text("ok".to_string())),
                            Err(e) => ConfidentValue::from_io_error(format!(
                                "file.write('{path_s}'): {e}"
                            )),
                        },
                    };
                    (result, false)
                }
            }
            ("toml", "parse") => {
                let text = builtin_text_arg(&arg_vals, 0);
                let type_name = builtin_text_arg(&arg_vals, 1);
                match self.type_registry.lookup(&type_name) {
                    None => (
                        ConfidentValue::from_parse_error(format!(
                            "toml.parse: unknown type '{type_name}'"
                        )),
                        true,
                    ),
                    Some(schema) => match crate::runtime::structured_parse::toml_to_record(
                        &text,
                        schema,
                        &self.type_registry,
                    ) {
                        Ok(v) => (ConfidentValue::deterministic(v), true),
                        Err(e) => (ConfidentValue::from_parse_error(e), true),
                    },
                }
            }
            ("json", "parse") => {
                let text = builtin_text_arg(&arg_vals, 0);
                let type_name = builtin_text_arg(&arg_vals, 1);
                match self.type_registry.lookup(&type_name) {
                    None => (
                        ConfidentValue::from_parse_error(format!(
                            "json.parse: unknown type '{type_name}'"
                        )),
                        true,
                    ),
                    Some(schema) => match crate::runtime::structured_parse::json_to_record(
                        &text,
                        schema,
                        &self.type_registry,
                    ) {
                        Ok(v) => (ConfidentValue::deterministic(v), true),
                        Err(e) => (ConfidentValue::from_parse_error(e), true),
                    },
                }
            }
            // text.to_number(s) — parse a text string to a number.
            // Unreadable text is a runtime error, like other failed
            // built-in calls; `try ... or 0` restores the old default.
            ("text", "to_number") => {
                let s = builtin_text_arg(&arg_vals, 0);
                match s.trim().parse::<f64>() {
                    Ok(n) if n.is_finite() => {
                        (ConfidentValue::deterministic(Value::Number(n)), true)
                    }
                    _ => {
                        const MAX_SHOWN: usize = 80;
                        let mut chars = s.chars();
                        let prefix: String = chars.by_ref().take(MAX_SHOWN).collect();
                        let shown = if chars.next().is_some() {
                            format!("{prefix}…")
                        } else {
                            prefix
                        };
                        return Err(RuntimeError::FlowError(format!(
                            "text.to_number: '{shown}' is not a number"
                        )));
                    }
                }
            }
            // text.replace(s, find, replacement) — substitute every
            // occurrence of `find` in `s` with `replacement`. Empty `find`
            // is a no-op (matches Rust's str::replace semantics).
            ("text", "replace") => {
                let s = builtin_text_arg(&arg_vals, 0);
                let find = builtin_text_arg(&arg_vals, 1);
                let replacement = builtin_text_arg(&arg_vals, 2);
                let out = if find.is_empty() {
                    s.into_owned()
                } else {
                    s.replace(find.as_ref(), replacement.as_ref())
                };
                (ConfidentValue::deterministic(Value::Text(out)), true)
            }
            _ => (ConfidentValue::deterministic(Value::Unit), false),
        };
        Ok(if pure {
            result.capped(min_confidence(&arg_vals))
        } else {
            result
        })
    }

    /// `knowledge.query`, `knowledge.list`, `knowledge.open`,
    /// `knowledge.supersede` — validate named arguments, evaluate them in
    /// source order, and run the store operation.
    /// Kept out of line and heap-pinned from `eval_expr` for the same Windows
    /// stack-size reason as `dispatch_builtin`.
    #[inline(never)]
    async fn dispatch_knowledge_call(
        &self,
        spec: &'static KnowledgeCallSpec,
        args: &[Spanned<CallArg>],
        call_span: Span,
        env: &mut Env,
    ) -> Result<ConfidentValue, RuntimeError> {
        parse_knowledge_call_args(spec, args, call_span).map_err(|errors| {
            RuntimeError::FlowError(
                errors
                    .into_iter()
                    .next()
                    .map(|e| e.message)
                    .unwrap_or_else(|| format!("{}: invalid arguments", spec.name)),
            )
        })?;

        // Evaluate arguments in source order, like every other call.
        let mut values: HashMap<&str, ConfidentValue> = HashMap::new();
        for arg in args {
            let value = self.eval_expr(&arg.node.value, env).await?;
            if let Some(label) = &arg.node.label {
                values.insert(label.node.as_str(), value);
            }
        }

        if spec.name == "knowledge.query" {
            let (query, _) = knowledge_text_arg(&mut values, spec, "query")?;
            let max_tokens = knowledge_whole_number_arg(&mut values, spec, "max_tokens")?;
            self.knowledge_recall(&query, max_tokens)
        } else if spec.name == "knowledge.list" {
            let (query, _) = knowledge_text_arg(&mut values, spec, "query")?;
            let limit = knowledge_whole_number_arg(&mut values, spec, "limit")?;
            self.knowledge_list(&query, limit)
        } else if spec.name == "knowledge.open" {
            let (id, _) = knowledge_text_arg(&mut values, spec, "id")?;
            let max_tokens = knowledge_whole_number_arg(&mut values, spec, "max_tokens")?;
            self.knowledge_open(&id, max_tokens)
        } else {
            let (id, _) = knowledge_text_arg(&mut values, spec, "id")?;
            let (content, confidence) = knowledge_text_arg(&mut values, spec, "content")?;
            self.knowledge_supersede(&id, &content, confidence)
        }
    }

    /// Wire the correlation driver + lifecycle helper for inbound event
    /// routing. When both are present, `emit_precomputed` will consult the
    /// driver before publishing and rehydrate the target session on a hit
    /// (issue #334).
    pub fn with_correlation(
        mut self,
        driver: crate::runtime::correlation_driver::CorrelationDriver,
        lifecycle: Arc<crate::runtime::agent_lifecycle::AgentLifecycle>,
    ) -> Self {
        self.correlation_driver = Some(driver);
        self.agent_lifecycle = Some(lifecycle);
        self
    }

    /// Set working directory for sandbox isolation (issue #194).
    pub fn with_working_dir(mut self, dir: impl Into<WorkDir>) -> Self {
        let dir = dir.into();
        if let Some(owner) = self.run_owner.as_ref() {
            dir.attach_owner(owner);
        }
        self.working_dir = Some(dir);
        self
    }

    /// Release the worktree lease when an agent ends (#904).
    pub(crate) fn clear_working_dir(&mut self) {
        self.working_dir = None;
    }

    /// Release the worktree lease and await its removal when this executor
    /// holds the last lease (#904).
    pub(crate) async fn release_working_dir(&mut self) {
        if let Some(dir) = self.working_dir.take() {
            dir.release().await;
        }
    }

    /// Resolve a path the program wrote against this agent's worktree (#902).
    /// Absolute paths are unchanged.
    fn resolve_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        match self.working_dir.as_deref() {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        }
    }

    /// Attach the source text used to turn a runtime span into line/column.
    /// A single file: its name is empty, so locations report line/column only.
    pub fn with_source(mut self, source: impl Into<Arc<str>>) -> Self {
        self.sources = Some(Arc::from([(Arc::from(""), source.into())]));
        self
    }

    /// Attach several source files, parsed at cumulative bases (a one-byte
    /// `"\n"` separator between files). A call-site location names its file
    /// and the line/column *within that file* instead of a byte range.
    pub fn with_sources(mut self, sources: &[(&str, &str)]) -> Self {
        if sources.is_empty() {
            self.sources = None;
            return self;
        }
        self.sources = Some(Arc::from(
            sources
                .iter()
                .map(|(name, text)| (Arc::from(*name), Arc::from(*text)))
                .collect::<Vec<_>>(),
        ));
        self
    }

    /// Hand a [`SourceFiles`] value on unchanged, as agents, systems and
    /// pool workers receive it.
    pub(crate) fn with_source_files(mut self, sources: Option<SourceFiles>) -> Self {
        self.sources = sources;
        self
    }

    /// Start a child chain at the given depth (pool workers inherit their
    /// caller's depth).
    pub(crate) fn with_call_depth(mut self, depth: usize) -> Self {
        self.call_depth = Arc::new(AtomicUsize::new(depth));
        self
    }

    pub(crate) fn current_call_depth(&self) -> usize {
        self.call_depth.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_call_depth(&self) {
        self.call_depth.store(0, Ordering::Relaxed);
    }

    /// `" at <name>: line <l>, column <c>"` for a multi-file program,
    /// `" at line <l>, column <c>"` for a single source, or empty when no
    /// source was attached — the function is named either way, and a bare
    /// byte range never is.
    fn call_location(&self, span: Span) -> String {
        let Some(sources) = &self.sources else {
            return String::new();
        };
        // Bases are cumulative with a one-byte separator between files, so
        // the ranges [base, base + len] never overlap — even for an empty
        // file, whose base is exactly one past the previous file's end.
        let mut base = 0usize;
        for (name, text) in sources.iter() {
            if span.start >= base && span.start <= base + text.len() {
                let location = line_column(text, span.start - base);
                return if name.is_empty() {
                    format!(" at {location}")
                } else {
                    format!(" at {name}: {location}")
                };
            }
            base += text.len() + 1;
        }
        String::new()
    }

    fn enter_call(
        &self,
        function: &str,
        call_site: Span,
    ) -> Result<CallDepthGuard<'_>, RuntimeError> {
        let depth = self.call_depth.fetch_add(1, Ordering::Relaxed) + 1;
        if depth > MAX_CALL_DEPTH {
            self.call_depth.fetch_sub(1, Ordering::Relaxed);
            return Err(RuntimeError::CallDepthExceeded {
                function: function.to_string(),
                limit: MAX_CALL_DEPTH,
                location: self.call_location(call_site),
            });
        }
        Ok(CallDepthGuard {
            depth: &self.call_depth,
        })
    }

    /// Attach a ForgeConfig for system runtime configuration.
    pub fn with_config(mut self, config: crate::config::ForgeConfig) -> Self {
        self.inbox_capacity = config.inbox_capacity();
        self.config = Some(config);
        self
    }

    /// Set the per-agent event inbox capacity handed to spawned agents (#607).
    pub fn with_inbox_capacity(mut self, capacity: usize) -> Self {
        self.inbox_capacity = capacity;
        self
    }

    /// Share the caller's `say` output buffer (#437).
    ///
    /// Spawned agents normally get a fresh output buffer, so a `forge run`
    /// parent that spawns agents and says nothing itself looks like a silent
    /// no-op to `outputs()` even though the children printed to stdout.
    /// Passing the parent's Arc here makes `run_program`'s observable-output
    /// check see the whole tree's output.
    pub fn with_shared_output(mut self, output: Arc<Mutex<Vec<String>>>) -> Self {
        self.output = output;
        self
    }

    /// Echo `say` output to stdout (default `true`). `forge run --json` sets
    /// `false` so the program's `say` lines stay out of stdout and appear only
    /// in the envelope's `data.output` (#475). Spawned children inherit it.
    pub fn with_stdout_echo(mut self, echo: bool) -> Self {
        self.stdout_echo = echo;
        self
    }

    /// Accumulate LLM cost for the run (#475). The tracker is shared with
    /// spawned children and pool workers so the envelope reports the whole run.
    pub fn with_cost_tracker(mut self, tracker: crate::llm::cost_tracker::CostTracker) -> Self {
        self.cost_tracker = Some(tracker);
        self
    }

    /// Inherit a parent run's cost tracker, if it has one (#475). `None` leaves
    /// the executor untracked rather than clearing an existing tracker, so a
    /// child built before the tracker was attached keeps working.
    pub fn with_cost_tracker_opt(
        mut self,
        tracker: Option<crate::llm::cost_tracker::CostTracker>,
    ) -> Self {
        if let Some(tracker) = tracker {
            self.cost_tracker = Some(tracker);
        }
        self
    }

    /// Attach a skill executor for LLM-mediated skill bridge (issue #40).
    pub fn with_skill_executor(
        mut self,
        executor: Arc<crate::runtime::skill_executor::SkillExecutor>,
    ) -> Self {
        self.skill_executor = Some(executor);
        self
    }

    /// Attach embedding provider and vector index for data.embed/data.search (issue #50).
    pub fn with_embeddings(
        mut self,
        provider: crate::llm::BoxedEmbeddingProvider,
        index: crate::runtime::vector_index::SharedVectorIndex,
    ) -> Self {
        self.embedding_provider = Some(provider);
        self.vector_index = Some(index);
        self
    }

    /// Attach an agent context for agent statement execution.
    pub fn with_agent_context(mut self, ctx: Arc<Mutex<AgentContext>>) -> Self {
        self.agent_context = Some(ctx);
        self
    }

    /// Attach an async timer engine for timer operations (issue #20).
    pub fn with_timer_engine(mut self, engine: Arc<Mutex<TimerEngine>>) -> Self {
        self.timer_engine = Some(engine);
        self
    }

    /// Attach the instance registry for runtime agent discovery (issue #82).
    pub fn with_instance_registry(
        mut self,
        registry: crate::runtime::instance_registry::SharedInstanceRegistry,
    ) -> Self {
        self.instance_registry = Some(registry);
        self
    }

    /// Attach the run owner that admits and tracks this run's spawns (#639).
    pub fn with_run_owner(mut self, owner: RunOwner) -> Self {
        if let Some(dir) = self.working_dir.as_ref() {
            dir.attach_owner(&owner);
        }
        self.run_owner = Some(owner);
        self
    }

    /// Set the agent identity sessions started by this executor act for (#692).
    pub fn with_identity(mut self, identity: AgentIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// The run owner this executor spawns under, if any.
    pub fn run_owner(&self) -> Option<&RunOwner> {
        self.run_owner.as_ref()
    }

    /// True when `run()` starts the program's system declaration (#643).
    fn runs_system(&self) -> bool {
        !self
            .program
            .items
            .iter()
            .any(|item| matches!(item.node, TopLevel::FnMain(_)))
            && self
                .program
                .items
                .iter()
                .any(|item| matches!(item.node, TopLevel::System(_)))
    }

    /// Set the owner, registry and bus this executor's run uses when they are
    /// missing, then return the prepared executor with the stop target that
    /// names exactly those handles (#643).
    pub fn prepare_run(mut self) -> (Self, ProgramStop) {
        if self.run_owner.is_none() {
            let owner = RunOwner::new();
            if let Some(dir) = self.working_dir.as_ref() {
                dir.attach_owner(&owner);
            }
            self.run_owner = Some(owner);
        }
        if self.instance_registry.is_none() {
            self.instance_registry =
                Some(Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new())));
        }
        if self.event_bus.is_none() {
            self.event_bus = Some(
                crate::runtime::event_bus::EventBus::new_shared_with_capacity(
                    self.tracer.clone(),
                    self.inbox_capacity,
                ),
            );
        }
        let mut stop = self.stop_handle_without_system();
        if self.runs_system() {
            stop.system = Some(self.system_shutdown.clone());
        }
        (self, stop)
    }

    pub(crate) fn stop_handle_without_system(&self) -> ProgramStop {
        let mut stop = ProgramStop::default();
        if let Some(owner) = self.run_owner.clone() {
            let registry = self
                .instance_registry
                .clone()
                .expect("a run owner always has its instance registry");
            stop.owners.push(ProgramOwner {
                owner,
                registry,
                bus: self.event_bus.clone(),
            });
        }
        if let Some(manager) = self.command_manager.clone() {
            stop.commands.push(manager);
        }
        stop
    }

    /// Attach the event bus for inter-agent communication (issue #83).
    pub fn with_event_bus(mut self, bus: crate::runtime::event_bus::SharedEventBus) -> Self {
        if let Some(ref mgr) = self.session_manager {
            mgr.set_event_bus(bus.clone());
        }
        if let Some(mgr) = self.lazy_session_manager.get() {
            mgr.set_event_bus(bus.clone());
        }
        self.event_bus = Some(bus);
        self
    }

    /// Attach storage for `data.store`/`data.get`/`data.list`/`data.delete` capabilities.
    pub fn with_storage(mut self, storage: crate::runtime::storage::SharedStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Get a clone of the storage handle (used to preserve storage across hot-reloads).
    pub fn storage_handle(&self) -> Option<crate::runtime::storage::SharedStorage> {
        self.storage.clone()
    }

    /// Attach a command manager for background process lifecycle (issue #162).
    pub fn with_command_manager(mut self, mgr: SharedCommandManager) -> Self {
        self.command_manager = Some(mgr);
        self
    }

    /// Get a reference to the command manager.
    pub fn command_manager(&self) -> Option<&SharedCommandManager> {
        self.command_manager.as_ref()
    }

    /// Attach a session manager for long-running external agent sessions (issue #190).
    pub fn with_session_manager(mut self, mgr: SharedSessionManager) -> Self {
        if let Some(ref bus) = self.event_bus {
            mgr.set_event_bus(bus.clone());
        }
        self.session_manager = Some(mgr);
        self
    }

    /// Get a reference to the session manager.
    pub fn session_manager(&self) -> Option<&SharedSessionManager> {
        self.session_manager.as_ref()
    }

    /// Attach a warden signal (used by agents) to sessions, lazily if the
    /// default session manager has not been built yet.
    pub fn set_session_warden_signal(&mut self, tx: tokio::sync::mpsc::Sender<AgentSignal>) {
        if let Some(ref mgr) = self.session_manager {
            mgr.set_warden_signal(tx.clone());
        }
        if let Some(mgr) = self.lazy_session_manager.get() {
            mgr.set_warden_signal(tx.clone());
        }
        self.session_warden_signal = Some(tx);
    }

    /// Return the configured session manager or build the default one on first
    /// use (#601). Recovery is done once at CLI startup; merely running a
    /// program never creates `.forge-data` or resumes sessions from here.
    fn session_manager_or_default(&self) -> SharedSessionManager {
        if let Some(mgr) = self.session_manager.as_ref() {
            return mgr.clone();
        }
        self.lazy_session_manager
            .get_or_init(|| {
                let mgr = crate::runtime::session_manager::new_shared_default_session_manager(
                    self.tracer.clone(),
                );
                if let Some(ref bus) = self.event_bus {
                    mgr.set_event_bus(bus.clone());
                }
                if let Some(ref tx) = self.session_warden_signal {
                    mgr.set_warden_signal(tx.clone());
                }
                mgr
            })
            .clone()
    }

    /// Configure persistent memory storage (issue #57).
    pub fn with_persistent_memory(
        mut self,
        storage: crate::runtime::storage::SharedStorage,
        agent_name: String,
    ) -> Self {
        self.storage = Some(storage);
        self.agent_name = Some(agent_name);
        self.memory_persistent = true;
        self
    }

    /// Get a reference to the agent context, if set.
    pub fn agent_context(&self) -> Option<&Arc<Mutex<AgentContext>>> {
        self.agent_context.as_ref()
    }

    /// Take a warden `nudge` waiting on this agent's context, if any. The
    /// agent's executor clones share the context, so a `reason` inside a
    /// task or flow stage the agent calls consumes it too; a pool worker runs
    /// on its own executor and does not take it.
    fn take_nudge(&self) -> bool {
        self.agent_context
            .as_ref()
            .is_some_and(|ctx| ctx.lock().unwrap_or_else(|e| e.into_inner()).take_nudge())
    }

    /// Get collected `say` output (for testing)
    pub fn outputs(&self) -> Vec<String> {
        self.output.lock().unwrap().clone()
    }

    /// Get the tracer, if enabled.
    pub fn tracer(&self) -> Option<&Tracer> {
        self.tracer.as_ref()
    }

    /// Get registered endpoints (for HTTP server).
    pub fn endpoints(&self) -> &HashMap<String, EndpointDecl> {
        &self.endpoint_map
    }

    /// Get the parsed program backing this executor.
    pub fn program(&self) -> &Program {
        &self.program
    }

    /// Get the event bus reference (for webhook wiring).
    pub fn event_bus(&self) -> Option<&crate::runtime::event_bus::SharedEventBus> {
        self.event_bus.as_ref()
    }

    /// Attach a standalone knowledge store for endpoint/webhook context.
    /// Allows `recall` and `learn` to work outside agent handlers.
    pub fn with_knowledge_store(
        mut self,
        ks: crate::runtime::knowledge_store::KnowledgeStore,
    ) -> Self {
        self.knowledge_store = Some(Arc::new(Mutex::new(ks)));
        self
    }

    /// Attach a pre-existing shared knowledge store (already wrapped in Arc<Mutex>).
    /// Used to share the same KS between the executor and agent context (#309).
    pub fn with_shared_knowledge_store_arc(
        mut self,
        ks: crate::runtime::knowledge_store::SharedKnowledgeStore,
    ) -> Self {
        self.knowledge_store = Some(ks);
        self
    }

    /// Get a clone of the shared knowledge store handle, if any.
    pub fn knowledge_store_handle(
        &self,
    ) -> Option<crate::runtime::knowledge_store::SharedKnowledgeStore> {
        self.knowledge_store.clone()
    }

    /// Shared store path for `recall`, `knowledge.query`, `knowledge.list`,
    /// `knowledge.open` and `knowledge.supersede`: agent store first, then a
    /// standalone endpoint/webhook store. `Ok(None)` means no store is
    /// attached; an agent without a store is an error for all knowledge
    /// operations.
    fn resolve_knowledge_store(
        &self,
    ) -> Result<Option<crate::runtime::knowledge_store::SharedKnowledgeStore>, RuntimeError> {
        if let Some(ref ctx_arc) = self.agent_context {
            let ks_arc = ctx_arc.lock().unwrap().knowledge_store.clone();
            match ks_arc {
                Some(ks_arc) => Ok(Some(ks_arc)),
                None => Err(RuntimeError::Unsupported(
                    "recall, knowledge.query, knowledge.list, knowledge.open and knowledge.supersede require an agent with a knowledge store".into(),
                )),
            }
        } else {
            Ok(self.knowledge_store.clone())
        }
    }

    /// Shared retrieval path for `recall` and `knowledge.query`: agent store
    /// first, then a standalone endpoint/webhook store, else empty with
    /// confidence 0 (or an error when an agent exists without a store).
    fn knowledge_recall(
        &self,
        query: &str,
        token_budget: usize,
    ) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ks_arc) = self.resolve_knowledge_store()? {
            let mut ks = ks_arc.lock().unwrap();
            Ok(ks.recall(query, token_budget))
        } else {
            Ok(ConfidentValue {
                value: Value::Text(String::new()),
                confidence: Some(0.0),
                source: crate::types::ConfidenceSource::KnowledgeRecall(0.0),
            })
        }
    }

    fn knowledge_list(&self, query: &str, limit: usize) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ks_arc) = self.resolve_knowledge_store()? {
            let ks = ks_arc.lock().unwrap();
            Ok(ks.list(query, limit))
        } else {
            Ok(ConfidentValue {
                value: Value::List(Vec::new()),
                confidence: Some(0.0),
                source: crate::types::ConfidenceSource::KnowledgeRecall(0.0),
            })
        }
    }

    fn knowledge_open(&self, id: &str, max_tokens: usize) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ks_arc) = self.resolve_knowledge_store()? {
            let mut ks = ks_arc.lock().unwrap();
            ks.open(id, max_tokens)
        } else {
            Err(RuntimeError::FlowError(format!(
                "knowledge.open: unknown id `{id}`"
            )))
        }
    }

    fn knowledge_supersede(
        &self,
        id: &str,
        content: &str,
        confidence: Option<f32>,
    ) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ks_arc) = self.resolve_knowledge_store()? {
            let mut ks = ks_arc.lock().unwrap();
            let new_id = ks.supersede(id, content, confidence)?;
            Ok(ConfidentValue::deterministic(Value::Text(new_id)))
        } else {
            Err(RuntimeError::FlowError(
                "knowledge.supersede: no knowledge store is attached".into(),
            ))
        }
    }

    async fn emit_named_args(
        &self,
        event_name: &str,
        args: &[Spanned<CallArg>],
        env: &mut Env,
    ) -> Result<(), RuntimeError> {
        let mut arg_vals = Vec::new();
        let mut fields = std::collections::HashMap::new();
        for arg in args {
            let val = self.eval_expr(&arg.node.value, env).await?;
            if let Some(ref label) = arg.node.label {
                fields.insert(label.node.clone(), val.clone());
            }
            arg_vals.push(val);
        }
        self.emit_precomputed(event_name, arg_vals, fields).await
    }

    async fn emit_precomputed(
        &self,
        event_name: &str,
        arg_vals: Vec<ConfidentValue>,
        fields: HashMap<String, ConfidentValue>,
    ) -> Result<(), RuntimeError> {
        check_publish_gates()?;
        let latch_overflow = |err: &RuntimeError| {
            if matches!(err, RuntimeError::InboxOverflow { .. }) {
                let _ = self.emit_overflow.set(err.clone());
            }
        };
        if reserved_event_fields(event_name).is_some() {
            return Err(RuntimeError::Unsupported(format!(
                "`{event_name}` is a reserved warden event published by the runtime"
            )));
        }
        if let Some(ref ctx_arc) = self.agent_context {
            self.with_open_publish_gates(|| {
                ctx_arc
                    .lock()
                    .unwrap()
                    .event_sink
                    .emitted
                    .push(EmittedEvent {
                        name: event_name.to_string(),
                        args: arg_vals,
                        fields,
                    });
                Ok(())
            })?;
        } else if let Some(ref bus) = self.event_bus {
            let source = self
                .agent_name
                .clone()
                .unwrap_or_else(|| "endpoint".to_string());
            let payload = crate::runtime::event_bus::EventPayload {
                event_name: event_name.to_string(),
                args: arg_vals,
                source_agent: source,
                fields,
            };

            // Correlation routing (issue #334): an inbound event matching a
            // persisted key rehydrates the owning specialist BEFORE publish so
            // the rehydrated session is subscribed when the event fans out.
            // Principle I: handlers never see empty state.
            let mut wake_guard = None;
            let mut correlation_wake: Option<(String, Option<String>)> = None;
            if let (Some(driver), Some(lifecycle)) =
                (&self.correlation_driver, &self.agent_lifecycle)
            {
                match driver.match_event(&payload) {
                    Ok(Some(hit)) => {
                        if let Some(t) = &self.tracer {
                            t.correlation_hit(
                                &hit.event_type,
                                &hit.field_name,
                                &hit.field_value,
                                &hit.target_alias,
                            );
                        }
                        match lifecycle
                            .rehydrate_or_spawn_for_publish(&hit.target_alias)
                            .await
                        {
                            Ok((_handle, guard)) => {
                                wake_guard = Some(guard);
                                correlation_wake =
                                    Some((hit.target_alias.clone(), hit.emit.clone()));
                            }
                            Err(e) => {
                                let message = e.to_string();
                                if let Some(t) = &self.tracer {
                                    t.session_rehydrate_failed(
                                        &hit.target_alias,
                                        "correlation",
                                        &message,
                                    );
                                }
                                match e {
                                    crate::runtime::agent_lifecycle::AgentLifecycleError::Storage(
                                        err,
                                    ) => return Err(err),
                                    crate::runtime::agent_lifecycle::AgentLifecycleError::EndingTimeout(
                                        _,
                                    )
                                    | crate::runtime::agent_lifecycle::AgentLifecycleError::WardenTimeout(
                                        _,
                                    ) => {
                                        return Err(RuntimeError::FlowError(format!(
                                            "correlation wake for '{}' failed: {message}",
                                            hit.target_alias
                                        )));
                                    }
                                    other => eprintln!(
                                        "correlation rehydrate failed for '{}': {other}",
                                        hit.target_alias
                                    ),
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        // Trace a miss only if at least one registered agent
                        // correlates on this event+field (otherwise every
                        // unrelated event emits a miss, which is noise).
                        if let Some(t) = &self.tracer {
                            if let Some((field, value)) = driver.first_registered_field(&payload) {
                                t.correlation_miss(&payload.event_name, &field, &value);
                            }
                        }
                    }
                    Err(_) => {}
                }
            }

            // #639 decision 7: the emit is dropped, under the bus read guard, if
            // the run is stopping or this executor's lifecycle has terminated —
            // a stop that begins after a correlation rehydrate must not publish
            // into a run that is being torn down.
            let bus_guard = match wake_guard {
                Some(guard) => guard,
                None => bus.clone().read_owned().await,
            };
            // A recorded overflow is reported before the lifecycle-stopped
            // drop (#607): an endpoint after a failed system must not answer 200.
            if let Some(err) = bus_guard.overflow_error() {
                latch_overflow(&err);
                return Err(err);
            }
            if self.run_owner().is_some_and(|owner| owner.is_stopped())
                || self
                    .agent_lifecycle
                    .as_ref()
                    .is_some_and(|lifecycle| lifecycle.is_terminated())
            {
                return Ok(());
            }
            // EventBus::publish traces event_emit internally (#325); don't double-trace here.
            // No agent context (#607): an emit from an endpoint or `fn main`
            // reports a full inbox without recording a terminal overflow.
            let correlation_emit = correlation_wake
                .as_ref()
                .and_then(|(_, emit)| emit.as_ref())
                .filter(|emit| *emit != &payload.event_name)
                .map(|emit| {
                    let mut emitted = payload.clone();
                    emitted.event_name = emit.clone();
                    emitted
                });
            let correlation_target = correlation_wake
                .as_ref()
                .map(|(_, emit)| emit.clone().unwrap_or_else(|| payload.event_name.clone()));
            let (outcome, emit_outcome) = self.with_open_publish_gates(|| {
                let outcome = bus_guard.publish_unrecorded(&payload);
                if outcome.overflow.is_some() {
                    return Ok((outcome, None));
                }
                let emitted = correlation_emit
                    .as_ref()
                    .map(|emitted| bus_guard.publish_unrecorded(emitted));
                Ok((outcome, emitted))
            })?;
            let emit_delivered = emit_outcome.as_ref().map(|outcome| outcome.delivered);
            if let Some(err) = outcome.overflow {
                latch_overflow(&err);
                return Err(err);
            }
            if let Some(emitted) = emit_outcome {
                if let Some(err) = emitted.overflow {
                    latch_overflow(&err);
                    return Err(err);
                }
            }
            if let (Some(target_event), Some((alias, _))) = (correlation_target, correlation_wake) {
                let delivered = emit_delivered.unwrap_or(outcome.delivered);
                if delivered == 0 {
                    return Err(RuntimeError::FlowError(format!(
                        "correlation wake for '{alias}' failed: event '{target_event}' reached no subscriber"
                    )));
                }
            }
        } else {
            return Err(RuntimeError::Unsupported("emit outside agent".into()));
        }
        Ok(())
    }

    async fn emit_session_hook(
        &self,
        hook: &SessionHook,
        payload: ConfidentValue,
        env: &Env,
    ) -> Result<(), RuntimeError> {
        let mut hook_env = env.clone();
        hook_env.push_scope();
        hook_env.bind("it", payload);
        self.emit_named_args(&hook.event.node, &hook.args, &mut hook_env)
            .await
    }

    fn run_budget_latched(&self) -> bool {
        self.cost_tracker
            .as_ref()
            .is_some_and(|tracker| tracker.is_latched_exhausted())
    }

    async fn emit_session_progress_hook(
        &self,
        hook: Option<&Spanned<SessionHook>>,
        payload: ConfidentValue,
        env: &Env,
    ) -> Result<(), RuntimeError> {
        let Some(hook) = hook else {
            return Ok(());
        };
        if self.run_budget_latched() {
            return Ok(());
        }
        self.emit_session_hook(&hook.node, payload, env).await
    }

    async fn deliver_queued_session_progress(
        &self,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
        hook: Option<&Spanned<SessionHook>>,
        env: &Env,
    ) -> Result<(), RuntimeError> {
        while let Ok(event) = rx.try_recv() {
            if let SessionEvent::Progress { payload, .. } = event {
                self.emit_session_progress_hook(hook, payload, env).await?;
            }
        }
        Ok(())
    }

    fn type_name_to_string(type_name: &TypeName) -> String {
        match type_name {
            TypeName::Text => "Text".to_string(),
            TypeName::Number => "Number".to_string(),
            TypeName::Bool => "Bool".to_string(),
            TypeName::Results => "Results".to_string(),
            TypeName::Report => "Report".to_string(),
            TypeName::Intent => "Intent".to_string(),
            TypeName::Summary => "Summary".to_string(),
            TypeName::Failure => "Failure".to_string(),
            TypeName::Classification => "Classification".to_string(),
            TypeName::Conversation => "Conversation".to_string(),
            TypeName::Profile => "Profile".to_string(),
            TypeName::SearchResults => "SearchResults".to_string(),
            TypeName::Request => "Request".to_string(),
            TypeName::Response => "Response".to_string(),
            TypeName::Headers => "Headers".to_string(),
            TypeName::AgentResult => "AgentResult".to_string(),
            TypeName::Custom(name) => name.clone(),
            TypeName::Array(inner, Some(size)) => {
                format!("{}[{}]", Self::type_name_to_string(inner), size)
            }
            TypeName::Array(inner, None) => format!("{}[]", Self::type_name_to_string(inner)),
        }
    }

    async fn eval_session_expr(
        &self,
        session: &SessionExpr,
        env: &mut Env,
    ) -> Result<ConfidentValue, RuntimeError> {
        let manager = self.session_manager_or_default();

        let name = format!("{}", self.eval_expr(&session.name, env).await?.value);
        let agent = match &session.agent {
            Some(agent_expr) => format!("{}", self.eval_expr(agent_expr, env).await?.value),
            None => "default".to_string(),
        };
        let prompt = match &session.prompt {
            Some(prompt_expr) => Some(format!("{}", self.eval_expr(prompt_expr, env).await?.value)),
            None => None,
        };
        let tools = match &session.tools {
            Some(tools_expr) => match self.eval_expr(tools_expr, env).await?.value {
                Value::Array(items) | Value::List(items) => items
                    .into_iter()
                    .map(|item| format!("{}", item.value))
                    .collect(),
                other => {
                    return Err(RuntimeError::TypeError {
                        expected: "Array".to_string(),
                        got: format!("{}", other),
                    })
                }
            },
            None => Vec::new(),
        };
        let budget_usd = match &session.budget {
            Some(budget_expr) => {
                let budget = self.eval_expr(budget_expr, env).await?;
                match budget.value {
                    Value::Number(n) => Some(n as f32),
                    other => {
                        return Err(RuntimeError::TypeError {
                            expected: "Number".to_string(),
                            got: format!("{}", other),
                        })
                    }
                }
            }
            None => None,
        };

        let mut config = SessionConfig::new(name, agent);
        config.prompt = prompt;
        config.tools = tools;
        config.timeout_secs = session
            .timeout
            .as_ref()
            .map(|dur| dur.node.to_std().as_secs());
        config.budget_usd = budget_usd;
        config.gives = session
            .gives
            .as_ref()
            .map(|gives| Self::type_name_to_string(&gives.node));

        // Admission before any worktree, stored session or driver start (#617).
        let context = SessionRunContext::new(
            self.identity.clone(),
            self.cost_tracker.clone(),
            self.tracer.clone(),
            self.run_owner.clone(),
        );
        SessionManager::admit(&context).map_err(Self::session_run_error_to_runtime)?;

        // Evaluate isolate modifier — create worktree for session (issue #194)
        if let Some(ref iso) = session.isolate {
            let branch_val = self.eval_expr(&iso.branch, env).await?;
            let branch = format!("{}", branch_val.value);
            let worktree =
                crate::runtime::sandbox::create_worktree_for(&branch, self.run_owner.clone())
                    .await
                    .map_err(|e| RuntimeError::FlowError(format!("session isolate: {}", e)))?;
            config.working_dir = Some(WorkDir::worktree(worktree));
        } else if let Some(ref dir) = self.working_dir {
            config.working_dir = Some(dir.clone());
        }
        // The expression holds a lease until its hooks finish (#753, #904).
        let _session_lease = config.working_dir.clone();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let listener: SessionListener = Arc::new(move |event| {
            let _ = tx.send(event);
        });

        // The session runs on behalf of this executor's agent (#692): its warden
        // signals name that instance as origin even without tracing, and its
        // reported cost counts against this run (#617).
        let run_fut = manager.run_to_completion_owned(config, vec![listener], context);
        tokio::pin!(run_fut);

        let result = loop {
            tokio::select! {
                biased;
                state = &mut run_fut => {
                    match state {
                        Err(error) => {
                            let session_error = Self::session_run_error_to_runtime(error);
                            // Deliver progress that arrived before the ending;
                            // the session's own error wins over a catchable
                            // hook failure, but an uncatchable one wins (#775).
                            match self
                                .deliver_queued_session_progress(
                                    &mut rx,
                                    session.on_progress.as_ref(),
                                    env,
                                )
                                .await
                            {
                                Err(hook_error)
                                    if self.is_uncatchable(&hook_error) =>
                                {
                                    break Err(hook_error);
                                }
                                _ => break Err(session_error),
                            }
                        }
                        Ok(state) => {
                            if let Err(error) = self
                                .deliver_queued_session_progress(
                                    &mut rx,
                                    session.on_progress.as_ref(),
                                    env,
                                )
                                .await
                            {
                                break Err(error);
                            }
                            let output =
                                state.output.unwrap_or_else(ConfidentValue::default_agent_result);
                            if let Some(ref hook) = session.on_complete {
                                if let Err(error) =
                                    self.emit_session_hook(&hook.node, output.clone(), env).await
                                {
                                    break Err(error);
                                }
                            }
                            break Ok(if matches!(session.gives.as_ref().map(|g| &g.node), Some(TypeName::AgentResult)) {
                                self.coerce_session_result_to_agent_result(output, state.cost_usd)
                            } else {
                                self.coerce_session_result_to_text(output)
                            });
                        }
                    }
                }
                event = rx.recv() => {
                    let Some(event) = event else {
                        continue;
                    };
                    if let SessionEvent::Progress { payload, .. } = event {
                        self.emit_session_progress_hook(
                            session.on_progress.as_ref(),
                            payload,
                            env,
                        )
                        .await?;
                    }
                }
            }
        };

        result
    }

    /// Check if a session result passes the verification gate for the given risk level.
    /// Returns Ok(()) if the action is allowed, or an error describing why it's blocked.
    /// Backward-compatible: allows everything when no verification engine is configured
    /// or when verification hasn't run yet (Pending status). Issue #205.
    pub fn check_verification_gate(
        result: &ConfidentValue,
        max_risk: RiskClass,
    ) -> Result<(), RuntimeError> {
        let vr = match Self::extract_verification_from_result(result) {
            Some(vr) => vr,
            None => return Ok(()), // No verification metadata — allow (backward compat)
        };

        match vr.status {
            VerificationStatus::Pending => Ok(()), // Not yet checked — allow
            VerificationStatus::Verified => {
                if vr.is_actionable(max_risk) {
                    Ok(())
                } else {
                    Err(RuntimeError::FlowError(format!(
                        "verification gate: result verified but risk class {:?} exceeds allowed {:?}",
                        vr.risk_class, max_risk
                    )))
                }
            }
            VerificationStatus::Contradicted => Err(RuntimeError::FlowError(format!(
                "verification gate: {} contradiction(s) detected — blocking {:?} action",
                vr.contradictions.len(),
                max_risk
            ))),
            VerificationStatus::Insufficient => {
                if max_risk >= RiskClass::ExternalSideEffect {
                    Err(RuntimeError::FlowError(
                        "verification gate: insufficient evidence for external side-effect action"
                            .to_string(),
                    ))
                } else {
                    Ok(()) // Allow lower-risk actions with insufficient evidence
                }
            }
            VerificationStatus::Error => Err(RuntimeError::FlowError(
                "verification gate: verification engine error — cannot authorize action"
                    .to_string(),
            )),
        }
    }

    /// Extract a VerificationResult from an AgentResult's metadata.verification field.
    fn extract_verification_from_result(result: &ConfidentValue) -> Option<VerificationResult> {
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

    fn coerce_session_result_to_text(&self, result: ConfidentValue) -> ConfidentValue {
        let ConfidentValue {
            value,
            confidence,
            source,
        } = result;
        match value {
            Value::Text(_) => ConfidentValue {
                value,
                confidence,
                source,
            },
            Value::Record(fields) => {
                let text = match Self::non_empty_text_field(&fields, "plan")
                    .or_else(|| Self::non_empty_text_field(&fields, "patch_summary"))
                {
                    Some(text) => text,
                    None if Self::is_agent_result_record(&fields) => String::new(),
                    None => format!("{}", Value::Record(fields)),
                };
                ConfidentValue {
                    value: Value::Text(text),
                    confidence,
                    source,
                }
            }
            other => match confidence {
                Some(c) => ConfidentValue::from_skill(Value::Text(format!("{}", other)), c),
                None => ConfidentValue::unknown(Value::Text(format!("{}", other))),
            },
        }
    }

    /// Skill-tagged text, or unknown when the source confidence is unknown.
    fn skill_text(text: String, confidence: Option<f32>) -> ConfidentValue {
        match confidence {
            Some(c) => ConfidentValue::from_skill(Value::Text(text), c),
            None => ConfidentValue::unknown(Value::Text(text)),
        }
    }

    fn non_empty_text_field(
        fields: &HashMap<String, ConfidentValue>,
        name: &str,
    ) -> Option<String> {
        match fields.get(name).map(|cv| &cv.value) {
            Some(Value::Text(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }
    }

    fn is_agent_result_record(fields: &HashMap<String, ConfidentValue>) -> bool {
        crate::types::agent_result_fields()
            .iter()
            .all(|(name, _)| fields.contains_key(*name))
    }

    fn coerce_session_result_to_agent_result(
        &self,
        result: ConfidentValue,
        total_cost_usd: f32,
    ) -> ConfidentValue {
        let incoming_confidence = result.confidence;
        let confidence_field = match incoming_confidence {
            Some(c) => ConfidentValue::deterministic(Value::Number(c as f64)),
            None => ConfidentValue::unknown(Value::Unit),
        };
        match result.value {
            Value::Record(mut fields) => {
                if fields.contains_key("cost_usd") {
                    fields.insert(
                        "cost_usd".to_string(),
                        ConfidentValue::deterministic(Value::Number(total_cost_usd as f64)),
                    );
                    if !fields.contains_key("confidence") {
                        fields.insert("confidence".to_string(), confidence_field);
                    }
                    ConfidentValue::from_agent_result_keeping_unknown(fields, incoming_confidence)
                } else {
                    let record_text = format!("{}", Value::Record(fields));
                    let mut defaults = ConfidentValue::default_agent_result_fields();
                    defaults.insert(
                        "plan".to_string(),
                        Self::skill_text(record_text.clone(), result.confidence),
                    );
                    defaults.insert(
                        "patch_summary".to_string(),
                        Self::skill_text(record_text, result.confidence),
                    );
                    defaults.insert(
                        "cost_usd".to_string(),
                        ConfidentValue::deterministic(Value::Number(total_cost_usd as f64)),
                    );
                    defaults.insert("confidence".to_string(), confidence_field);
                    ConfidentValue::from_agent_result_keeping_unknown(defaults, incoming_confidence)
                }
            }
            other => {
                let text = format!("{}", other);
                let mut fields = ConfidentValue::default_agent_result_fields();
                fields.insert(
                    "plan".to_string(),
                    Self::skill_text(text.clone(), result.confidence),
                );
                fields.insert(
                    "patch_summary".to_string(),
                    Self::skill_text(text, result.confidence),
                );
                fields.insert(
                    "cost_usd".to_string(),
                    ConfidentValue::deterministic(Value::Number(total_cost_usd as f64)),
                );
                fields.insert("confidence".to_string(), confidence_field);
                ConfidentValue::from_agent_result_keeping_unknown(fields, incoming_confidence)
            }
        }
    }

    /// Execute an endpoint body with the given arguments and optional request context.
    pub async fn exec_endpoint(
        &self,
        name: &str,
        args: HashMap<String, ConfidentValue>,
        request: Option<ConfidentValue>,
    ) -> Result<EndpointResult, RuntimeError> {
        let endpoint = self
            .endpoint_map
            .get(name)
            .ok_or_else(|| RuntimeError::NotCallable {
                name: name.to_string(),
            })?;

        // Derive default content-type from return type annotation
        let default_ct = endpoint.return_type.as_ref().and_then(|ot| {
            ot.node.types.first().and_then(|tn| match &tn.node {
                crate::ast::TypeName::Text => Some("text/plain".to_string()),
                _ => None,
            })
        });

        let mut env = Env::new();
        if let Some(req) = request {
            env.bind("request", req);
        }
        for (k, v) in args {
            env.bind(&k, v);
        }

        // Each request gets its own latch: concurrent endpoints must not see
        // one another's overflow (#607).
        let exec = self.with_fresh_overflow_latch();
        let result = match exec.exec_stmts(&endpoint.body, &mut env).await {
            Ok(val) => Ok(EndpointResult {
                value: val,
                status: None,
                content_type: None,
                default_content_type: default_ct,
            }),
            Err(RuntimeError::GiveSignal(val, status, content_type)) => Ok(EndpointResult {
                value: val,
                status,
                content_type,
                default_content_type: default_ct,
            }),
            Err(e) => Err(e),
        };
        // Whatever the body returned, a latched overflow is the endpoint's
        // result (#607).
        if let Some(err) = exec.emit_overflow.get() {
            return Err(err.clone());
        }
        result
    }

    /// The terminal overflow observed by this executor tree: the bus watch or
    /// an emit this tree latched (#607).
    fn observed_overflow(
        &self,
        overflow_rx: Option<&tokio::sync::watch::Receiver<Option<RuntimeError>>>,
    ) -> Option<RuntimeError> {
        overflow_rx
            .and_then(|rx| rx.borrow().clone())
            .or_else(|| self.emit_overflow.get().cloned())
    }

    /// A clone that starts a fresh latch (#607): each run and endpoint request
    /// must not inherit an overflow from an earlier one.
    fn with_fresh_overflow_latch(&self) -> Self {
        let mut exec = self.clone();
        exec.emit_overflow = Arc::new(OnceLock::new());
        exec.call_depth.store(0, Ordering::Relaxed);
        exec
    }

    /// Run a synchronous publish step with every enclosing gate open (#741):
    /// the gates stay locked until the closure returns, so closing a gate
    /// waits for a publish that has begun and refuses one that comes after.
    fn with_open_publish_gates<T>(
        &self,
        publish: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let gates = ACTIVE_PUBLISH_GATES
            .try_with(|gates| gates.clone())
            .unwrap_or_default();
        if gates.is_empty() {
            return publish();
        }
        // Outer gates come before inner gates in the list, so every task that
        // holds two gates takes them in the same order.
        let mut guards = Vec::with_capacity(gates.len());
        for gate in &gates {
            guards.push(gate.lock_open()?);
        }
        let result = publish();
        drop(guards);
        result
    }

    /// Run the program starting from `fn main`, or from a `system` declaration
    /// if no `fn main` is present.
    fn budget_runtime_error(tracker: &crate::llm::cost_tracker::CostTracker) -> RuntimeError {
        Self::runtime_budget_error_from(tracker.budget_error())
    }

    fn runtime_budget_error_from(error: crate::llm::cost_tracker::BudgetError) -> RuntimeError {
        match error {
            crate::llm::cost_tracker::BudgetError::Exceeded { spent, budget } => {
                RuntimeError::BudgetExceeded { spent, budget }
            }
        }
    }

    fn session_run_error_to_runtime(error: SessionRunError) -> RuntimeError {
        match error {
            SessionRunError::Budget(error) => Self::runtime_budget_error_from(error),
            SessionRunError::Other(error) => RuntimeError::FlowError(error),
        }
    }

    /// True when the run this executor works for has stopped: its `RunOwner`
    /// is stopped, or a program stop without an owner stopped the session
    /// managers.
    fn run_stopped(&self) -> bool {
        self.run_owner.as_ref().is_some_and(RunOwner::is_stopped)
            || self
                .session_manager
                .as_ref()
                .is_some_and(|manager| manager.stopping_for_exit())
            || self
                .lazy_session_manager
                .get()
                .is_some_and(|manager| manager.stopping_for_exit())
    }

    /// Whether `try ... or` and a task's `if fails` must pass `error` through.
    /// A stopped run catches nothing, whatever the error says.
    fn is_uncatchable(&self, error: &RuntimeError) -> bool {
        self.run_stopped() || Self::is_uncatchable_runtime_error(error)
    }

    /// The error a failed `try` or task body raises instead of being caught:
    /// a latched overflow wins, then an uncatchable error passes through.
    /// `None` means the error may be caught.
    fn uncatchable_error(&self, error: &RuntimeError) -> Option<RuntimeError> {
        if let Some(overflow) = self.emit_overflow.get() {
            return Some(overflow.clone());
        }
        self.is_uncatchable(error).then(|| error.clone())
    }

    /// Non-sensitive category for a handled failure's trace frame. Only a
    /// catchable failure reaches here (`uncatchable_error` filters control
    /// signals, budget, overflow and refusals); the error message itself
    /// stays out: it can carry prompts, output or secrets.
    fn trace_error_kind(error: &RuntimeError) -> &'static str {
        match error {
            RuntimeError::UndefinedVariable { .. } => "undefined_variable",
            RuntimeError::UnknownFunction { .. } => "unknown_function",
            RuntimeError::UnknownMethod { .. } => "unknown_method",
            RuntimeError::TypeError { .. } => "type_error",
            RuntimeError::NoMainFunction => "no_main_function",
            RuntimeError::NotCallable { .. } => "not_callable",
            RuntimeError::CallArgumentError(_) => "call_argument_error",
            RuntimeError::CallDepthExceeded { .. } => "call_depth_exceeded",
            RuntimeError::DivisionByZero => "division_by_zero",
            RuntimeError::IndexOutOfBounds { .. } => "index_out_of_bounds",
            RuntimeError::LLMError(_) => "llm_error",
            RuntimeError::Unsupported(_) => "unsupported",
            RuntimeError::FlowError(_) => "flow_error",
            RuntimeError::PoolError(_) => "pool_error",
            RuntimeError::RetryLimitExceeded { .. } => "retry_limit_exceeded",
            RuntimeError::Storage { .. } => "storage_error",
            RuntimeError::DuplicateAgentState { .. } => "duplicate_agent_state",
            RuntimeError::HandlerTimeout { .. } => "handler_timeout",
            RuntimeError::StuckRecoveryFailed { .. } => "stuck_recovery_failed",
            _ => "error",
        }
    }

    /// Whether an error is a control-flow signal or a terminal refusal that
    /// `try ... or` and a task's `if fails` must both let through. Every
    /// `RuntimeError` variant is listed so a new variant cannot default into
    /// being catchable. A stopped run is checked first in `is_uncatchable`.
    fn is_uncatchable_runtime_error(error: &RuntimeError) -> bool {
        match error {
            // Control-flow signals: not failures.
            RuntimeError::GiveSignal(..) | RuntimeError::RetireSignal | RuntimeError::Exit(_) => {
                true
            }
            // Budget and run-level terminal stops.
            RuntimeError::BudgetExceeded { .. } | RuntimeError::InboxOverflow { .. } => true,
            // Refusals that are not the run's stop state: a closed flow-stage
            // gate, a spawn refused before a stopped run, or session managers
            // ended by a program stop without a run owner.
            RuntimeError::FlowError(message)
                if message == PUBLISH_REFUSED
                    || message == SPAWN_REFUSED
                    || message == SESSION_MANAGER_STOPPING =>
            {
                true
            }
            // Failures: catchable by both `try ... or` and `if fails`.
            RuntimeError::UndefinedVariable { .. }
            | RuntimeError::UnknownFunction { .. }
            | RuntimeError::UnknownMethod { .. }
            | RuntimeError::TypeError { .. }
            | RuntimeError::NoMainFunction
            | RuntimeError::NotCallable { .. }
            | RuntimeError::CallArgumentError(_)
            | RuntimeError::CallDepthExceeded { .. }
            | RuntimeError::DivisionByZero
            | RuntimeError::IndexOutOfBounds { .. }
            | RuntimeError::LLMError(_)
            | RuntimeError::Unsupported(_)
            | RuntimeError::MaxAgents(_)
            | RuntimeError::FlowError(_)
            | RuntimeError::PoolError(_)
            | RuntimeError::RetryLimitExceeded { .. }
            | RuntimeError::Storage { .. }
            | RuntimeError::DuplicateAgentState { .. }
            | RuntimeError::HandlerTimeout { .. }
            | RuntimeError::StuckRecoveryFailed { .. } => false,
        }
    }

    /// Consume the detached registry while a `fn main` body runs (#623
    /// decision 2): take the finished handles, await them *outside* the
    /// registry lock, record their results and return the first terminal child
    /// error (budget, retry limit, inbox overflow, exit, or a fatal state error).
    async fn drain_detached(
        registry: &SharedInstanceRegistry,
        owner: &RunOwner,
    ) -> Option<RuntimeError> {
        let finished = registry.write().await.take_detached_finished(Some(owner));
        for handle in finished {
            let result = handle.await;
            registry
                .write()
                .await
                .record_detached_result(Some(owner), result);
        }
        registry
            .write()
            .await
            .take_detached_terminal_error(Some(owner))
    }

    /// Stop everything a `fn main` run owns (#639): this executor's background
    /// commands, then the owner's instances and tasks, all inside one deadline.
    /// Normal completion never
    /// calls this — only a terminal exit seals the owner (plan decision 12).
    async fn stop_run(&self, owner: &RunOwner, registry: &SharedInstanceRegistry) {
        let mut stop = ProgramStop {
            owners: vec![ProgramOwner {
                owner: owner.clone(),
                registry: registry.clone(),
                bus: self.event_bus.clone(),
            }],
            ..ProgramStop::default()
        };
        if let Some(ref manager) = self.command_manager {
            stop.commands.push(manager.clone());
        }
        // Decision 3: work that has not ended is reported, never presented as
        // stopped. A task inside a synchronous call cannot be aborted, so the
        // stop is bounded and this is the honest record of what it left.
        let mut no_run = None;
        let (_clean, outstanding) =
            stop_program_work_count(&stop, DETACHED_STOP_LIMIT, &mut no_run).await;
        if outstanding > 0 {
            eprintln!(
                "warning: run stopped with {outstanding} task(s) or instance(s) still outstanding"
            );
        }
    }

    fn provider_error_to_runtime(error: crate::llm::ProviderError) -> RuntimeError {
        match error {
            crate::llm::ProviderError::Budget(e) => Self::runtime_budget_error_from(e),
            other => RuntimeError::LLMError(other.to_string()),
        }
    }

    /// Admission hook for provider attempts: only pass the tracker when this
    /// call can charge, so a free call under a zero limit still runs. The
    /// registry checks it before every attempt in the chain/fallback walk.
    fn llm_admission(
        &self,
        hint: Option<&crate::llm::CapabilityHint>,
    ) -> Option<&crate::llm::cost_tracker::CostTracker> {
        let tracker = self.cost_tracker.as_ref()?;
        if !tracker.has_limit() {
            return None;
        }
        if !crate::llm::cost_tracker::providers_may_charge(&self.providers, hint) {
            return None;
        }
        if let Some(ref tracer) = self.tracer {
            tracker.attach_tracer(tracer.clone());
        }
        Some(tracker)
    }

    /// Refuse an exhausted run's embedding call before dispatch unless the
    /// embedding provider reports a zero price (e.g. the mock provider).
    fn ensure_embedding_budget(&self) -> Result<(), RuntimeError> {
        let Some(ref tracker) = self.cost_tracker else {
            return Ok(());
        };
        if !tracker.is_exhausted() {
            return Ok(());
        }
        let may_charge = self.embedding_provider.as_ref().is_some_and(|provider| {
            let cost = provider.cost_per_1k_tokens();
            !cost.is_finite() || cost > 0.0
        });
        if !may_charge {
            return Ok(());
        }
        if let Some(ref tracer) = self.tracer {
            tracker.attach_tracer(tracer.clone());
        }
        Err(Self::budget_runtime_error(tracker))
    }

    /// Accumulate an LLM call's tokens and cost into the run tracker (#475),
    /// returning the typed budget error when the record crosses the limit
    /// (#602). Callers trace the response first, then propagate this result.
    fn track_usage(
        &self,
        tokens_in: u32,
        tokens_out: u32,
        cost_usd: f32,
    ) -> Result<(), RuntimeError> {
        if let Some(ref tracker) = self.cost_tracker {
            if let Some(ref tracer) = self.tracer {
                tracker.attach_tracer(tracer.clone());
            }
            match tracker.record_usage(tokens_in, tokens_out, cost_usd) {
                Ok(()) => {}
                Err(_) => {
                    return Err(Self::budget_runtime_error(tracker));
                }
            }
        }
        Ok(())
    }

    pub async fn run(&self) -> Result<ConfidentValue, RuntimeError> {
        let overflow_rx = match self.event_bus.as_ref() {
            Some(bus) => Some(bus.read().await.overflow_watch()),
            None => None,
        };
        if self.storage.is_none() {
            let mut warned = std::collections::HashSet::new();
            for item in &self.program.items {
                if let TopLevel::Agent(agent) = &item.node {
                    if agent.memory_persistent && warned.insert(agent.name.node.clone()) {
                        eprintln!(
                            "warning: agent '{}' declares persistent memory but no storage is configured; set FORGE_STORAGE_ROOT or [storage] root",
                            agent.name.node
                        );
                    }
                }
            }
        }

        // Try fn main first
        let main_decl = self.program.items.iter().find_map(|item| match &item.node {
            TopLevel::FnMain(m) => Some(m),
            _ => None,
        });

        if let Some(main_decl) = main_decl {
            let mut env = Env::new();
            // #623 decision 1: a `fn main` run owns an instance registry, so a
            // descendant spawned from an inline agent handler is tracked. A
            // caller-supplied registry is reused; otherwise this run gets one.
            let registry = self.instance_registry.clone().unwrap_or_else(|| {
                Arc::new(tokio::sync::RwLock::new(
                    crate::runtime::instance_registry::InstanceRegistry::new(),
                ))
            });
            // #639: the run owns its spawns. A caller-supplied owner is used
            // (so a test or a supervisor can observe the stop); otherwise this
            // run gets one. Background commands go under the same owner.
            let owner = self.run_owner.clone().unwrap_or_default();
            if let Some(ref mgr) = self.command_manager {
                mgr.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_owner(owner.clone());
            }
            let exec = self
                .with_fresh_overflow_latch()
                .with_instance_registry(registry.clone())
                .with_run_owner(owner.clone());
            let mut body = exec.exec_stmts(&main_decl.body, &mut env);

            // Decision 2: keep reading detached results while the body runs. An
            // inline parent can stay alive after its child failed, so reading
            // only after the body ends would never return.
            let body_result = loop {
                tokio::select! {
                    // The body's own result wins over a detached error when both
                    // are ready in the same poll (#623 decision 4).
                    biased;
                    result = &mut body => break result,
                    _ = tokio::time::sleep(DETACHED_POLL_INTERVAL) => {}
                }
                if let Some(e) = exec.observed_overflow(overflow_rx.as_ref()) {
                    drop(body);
                    self.stop_run(&owner, &registry).await;
                    return Err(e);
                }
                // Never wait for the registry lock here: the body is not polled
                // while this runs, and a body queued on that lock is the only
                // future that can release the guard it waits for. The lock is
                // FIFO, so a waiting monitor would be handed the lock only after
                // the unpolled body released its own, and the run would never
                // return. A contended tick is skipped; finished results are read
                // on the next one.
                let finished = match registry.try_write() {
                    Ok(mut registry) => registry.take_detached_finished(Some(&owner)),
                    Err(_) => continue,
                };
                for handle in finished {
                    // Finished handles: awaiting one does not suspend.
                    if let Ok(Err(e)) = handle.await {
                        if detached_terminal(&e) {
                            drop(body);
                            self.stop_run(&owner, &registry).await;
                            return Err(e);
                        }
                    }
                }
            };

            // Decision 4: an error raised by the body itself wins over a
            // detached one; either way the descendants are stopped.
            let body_failed = matches!(
                &body_result,
                Err(e) if !matches!(e, RuntimeError::GiveSignal(..) | RuntimeError::RetireSignal)
            );
            if body_failed {
                let error = match exec.observed_overflow(overflow_rx.as_ref()) {
                    Some(e) => e,
                    None => match body_result {
                        Err(e) => e,
                        Ok(_) => unreachable!("body_failed means a terminal error"),
                    },
                };
                self.stop_run(&owner, &registry).await;
                return Err(error);
            } else {
                // Decision 3: wait for every detached descendant, with or
                // without a budget. Children can spawn children, so re-check
                // until nothing is running and nothing finished is unconsumed.
                let mut cleanup_deadline: Option<tokio::time::Instant> = None;
                loop {
                    if let Some(e) = exec.observed_overflow(overflow_rx.as_ref()) {
                        self.stop_run(&owner, &registry).await;
                        return Err(e);
                    }
                    if let Some(e) = Self::drain_detached(&registry, &owner).await {
                        self.stop_run(&owner, &registry).await;
                        return Err(e);
                    }
                    let detached_idle = {
                        let mut reg = registry.write().await;
                        let idle = reg.detached_running(Some(&owner)) == 0
                            && !reg.has_finished_detached(Some(&owner));
                        if idle {
                            // Not closed: a caller may run again with this
                            // owner (#651).
                            reg.drop_detached(&owner);
                        }
                        idle
                    };
                    if detached_idle {
                        // Agents and pool workers have their own command
                        // managers, so this ends only what this body started.
                        // What a descendant started stays until that
                        // descendant is done, which is why this runs only once
                        // no detached descendant is still running: a live
                        // background command is an owner cleanup task, and
                        // normal completion ends it and waits for its
                        // watcher/reaping instead of waiting for its timeout.
                        if let Some(ref mgr) = self.command_manager {
                            mgr.lock().unwrap_or_else(|e| e.into_inner()).shutdown_all();
                        }
                        let running = owner.cleanup_running();
                        if running == 0 {
                            break;
                        }
                        // Bounded (#655): with every other part of the run
                        // idle, one deadline on the cleanup tasks. A stalled
                        // removal cannot hold the run forever, and what is
                        // still running is reported.
                        let deadline = *cleanup_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + DETACHED_STOP_LIMIT
                        });
                        if tokio::time::Instant::now() >= deadline {
                            eprintln!(
                                "warning: run completed with {running} cleanup task(s) still running"
                            );
                            break;
                        }
                    } else {
                        // A later idle period gets a fresh deadline (#655): work
                        // that arrives mid-wait must not leave an expired
                        // deadline behind for it.
                        cleanup_deadline = None;
                    }
                    tokio::time::sleep(DETACHED_POLL_INTERVAL).await;
                }
            }

            if let Some(e) = exec.observed_overflow(overflow_rx.as_ref()) {
                self.stop_run(&owner, &registry).await;
                return Err(e);
            }

            return match body_result {
                Ok(val) => Ok(val),
                Err(RuntimeError::GiveSignal(val, ..)) => Ok(val),
                Err(RuntimeError::RetireSignal) => Ok(ConfidentValue::deterministic(Value::Unit)),
                Err(e) => Err(e),
            };
        }

        // Fall back to system declaration
        let system_decl = self.program.items.iter().find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s),
            _ => None,
        });

        if let Some(system_decl) = system_decl {
            let system_config = self.config.as_ref().and_then(|c| c.system.as_ref());
            // System agents write into this run's record (#550): same `say`
            // buffer, stdout echo and cost tracker as `fn main` and children.
            let mut system_runtime = crate::runtime::system::SystemRuntime::new_with_skills(
                system_decl,
                &self.program,
                self.providers.clone(),
                self.tracer.clone(),
                system_config,
                self.skill_executor.clone(),
            )?
            .with_run_record(
                self.output.clone(),
                self.stdout_echo,
                self.cost_tracker.clone(),
            )
            .with_source(self.sources.clone());
            if let Some(ref owner) = self.run_owner {
                system_runtime = system_runtime.with_run_owner(owner.clone());
            }
            system_runtime = system_runtime.with_shutdown_handle(self.system_shutdown.clone());
            if let Some(registry) = self.instance_registry.clone() {
                let bus = self
                    .event_bus
                    .clone()
                    .unwrap_or_else(|| system_runtime.event_bus().clone());
                system_runtime = system_runtime.with_shared_infrastructure(bus, registry);
            }
            if let Some(ref storage) = self.storage {
                system_runtime = system_runtime.with_shared_storage(storage.clone());
            }
            system_runtime.start().await?;
            return Ok(ConfidentValue::deterministic(Value::Unit));
        }

        Err(RuntimeError::NoMainFunction)
    }

    /// Extract a static topology snapshot from the compiled system declaration
    /// without starting the system runtime. Returns `None` if no system is declared.
    pub fn extract_topology(&self) -> Option<crate::runtime::system::TopologySnapshot> {
        self.build_system_runtime()
            .ok()
            .flatten()
            .map(|rt| rt.topology_snapshot())
    }

    /// Build a SystemRuntime from the program's system declaration without
    /// starting it. Returns `None` if no system is declared.
    pub fn build_system_runtime(
        &self,
    ) -> Result<Option<crate::runtime::system::SystemRuntime>, RuntimeError> {
        let system_decl = self.program.items.iter().find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s),
            _ => None,
        });
        match system_decl {
            Some(decl) => {
                let system_config = self.config.as_ref().and_then(|c| c.system.as_ref());
                let mut runtime = crate::runtime::system::SystemRuntime::new_with_skills(
                    decl,
                    &self.program,
                    self.providers.clone(),
                    self.tracer.clone(),
                    system_config,
                    self.skill_executor.clone(),
                )?
                .with_source(self.sources.clone());
                if let Some(ref storage) = self.storage {
                    runtime = runtime.with_shared_storage(storage.clone());
                }
                if self.cost_tracker.is_some() {
                    runtime = runtime.with_run_record(
                        self.output.clone(),
                        self.stdout_echo,
                        self.cost_tracker.clone(),
                    );
                }
                Ok(Some(runtime))
            }
            None => Ok(None),
        }
    }

    // ── Statement execution ───────────────────────────────────────────────────

    /// `transition to <state>`: evaluate the conditions of the edges that
    /// match the current state and target, on the agent's memory, then apply
    /// the transition. Called via `Box::pin` from `exec_stmt`, as
    /// `dispatch_builtin` is from `eval_expr`, so this helper's async state
    /// machine lives on the heap instead of in `exec_stmt`'s.
    #[inline(never)]
    async fn exec_transition_to(&self, state: &Spanned<String>) -> Result<(), RuntimeError> {
        let Some(ref ctx_arc) = self.agent_context else {
            return Err(RuntimeError::Unsupported("transition outside agent".into()));
        };
        // Copy the current state, matching edges and memory under
        // the lock, then release it: evaluating a condition may
        // await (pure calls yield on the coop budget).
        let (from, edges, memory) = {
            let ctx = ctx_arc.lock().unwrap();
            let Some(ref sm) = ctx.state_machine else {
                return Err(RuntimeError::Unsupported(
                    "transition without lifecycle".into(),
                ));
            };
            let from = sm.current.clone();
            let edges: Vec<crate::runtime::state_machine::TransitionEdge> = sm
                .graph
                .get(&from)
                .map(|edges| {
                    edges
                        .iter()
                        .filter(|edge| edge.to == state.node)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            (from, edges, ctx.memory.to_record())
        };
        // One `StateTransition` per `transition to` attempt, written after
        // the state changed or the transition was refused. No agent lock is
        // held here; the payload carries no memory, condition or error text.
        let emit = |from: &str, outcome: &str, reason: Option<&str>| {
            if let Some(ref tracer) = self.tracer {
                let agent = self
                    .identity
                    .as_ref()
                    .map(|identity| identity.agent.as_str())
                    .unwrap_or("");
                tracer.state_transition(agent, from, &state.node, outcome, reason);
            }
        };
        if edges.is_empty() {
            emit(&from, "refused", Some("no_such_transition"));
            return Err(RuntimeError::FlowError(
                crate::runtime::state_machine::StateError::IllegalTransition {
                    from,
                    to: state.node.clone(),
                }
                .to_string(),
            ));
        }
        let location = |span: Span| {
            let location = self.call_location(span);
            if location.is_empty() {
                format!(" at bytes {}..{}", span.start, span.end)
            } else {
                location
            }
        };
        let mut condition_env = Env::new();
        condition_env.bind("memory", memory);
        let mut permitted = false;
        let mut false_conditions = Vec::new();
        for edge in &edges {
            let Some(condition) = &edge.condition else {
                permitted = true;
                break;
            };
            // Errors inside the condition are passed on unchanged; the trace
            // records only that the condition errored, never its text.
            let value = match self.eval_expr(condition, &mut condition_env).await {
                Ok(value) => value,
                Err(error) => {
                    emit(&from, "refused", Some("condition_error"));
                    return Err(error);
                }
            };
            if !value.sure() {
                emit(&from, "refused", Some("condition_unsure"));
                let confidence = match value.confidence {
                    Some(c) => format!("(confidence {c:.2})"),
                    None => "(confidence unknown)".to_string(),
                };
                return Err(RuntimeError::FlowError(format!(
                    "condition for transition from '{}' to '{}' is not sure {}{}",
                    from,
                    state.node,
                    confidence,
                    location(condition.span)
                )));
            }
            if truthy(&value) {
                permitted = true;
                break;
            }
            false_conditions.push(format!("condition{} is false", location(condition.span)));
        }
        if !permitted {
            emit(&from, "refused", Some("condition_false"));
            return Err(RuntimeError::FlowError(format!(
                "no transition from '{}' to '{}': {}",
                from,
                state.node,
                false_conditions.join("; ")
            )));
        }
        let changed_from = {
            let mut ctx = ctx_arc.lock().unwrap();
            let Some(ref mut sm) = ctx.state_machine else {
                return Err(RuntimeError::Unsupported(
                    "transition without lifecycle".into(),
                ));
            };
            if sm.current != from {
                Some(sm.current.clone())
            } else {
                sm.current = state.node.clone();
                None
            }
        };
        if let Some(current) = changed_from {
            emit(&from, "refused", Some("state_changed"));
            return Err(RuntimeError::FlowError(format!(
                "no transition from '{}' to '{}': state changed to '{}' while \
                 the condition was evaluated",
                from, state.node, current
            )));
        }
        emit(&from, "changed", None);
        Ok(())
    }

    /// Execute a list of statements. `give` propagates as `GiveSignal` error
    /// so it can cross if/else/match/for boundaries. Callers at function
    /// boundaries (call_task, call_pure, call_flow, run) must catch it.
    pub(crate) fn exec_stmts<'a>(
        &'a self,
        stmts: &'a [Spanned<Stmt>],
        env: &'a mut Env,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ConfidentValue, RuntimeError>> + Send + 'a>,
    > {
        Box::pin(async move {
            for stmt in stmts {
                self.exec_stmt(stmt, env).await?;
            }
            Ok(ConfidentValue::deterministic(Value::Unit))
        })
    }

    fn exec_stmt<'a>(
        &'a self,
        stmt: &'a Spanned<Stmt>,
        env: &'a mut Env,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), RuntimeError>> + Send + 'a>>
    {
        Box::pin(async move {
            check_publish_gates()?;
            match &stmt.node {
                Stmt::Bind(name, expr) => {
                    let val = self.eval_expr(expr, env).await?;
                    env.bind(&name.node, val);
                }

                Stmt::Say(expr) => {
                    let val = self.eval_expr(expr, env).await?;
                    let text = format!("{}", val.value);
                    if let Some(ref tracer) = self.tracer {
                        tracer.say(&text);
                    }
                    if self.stdout_echo {
                        println!("{}", text);
                    }
                    self.output.lock().unwrap().push(text);
                }

                Stmt::Give(expr, metas) => {
                    let val = self.eval_expr(expr, env).await?;
                    let mut status: Option<u16> = None;
                    let mut content_type: Option<String> = None;
                    for meta in metas {
                        let meta_val = self.eval_expr(&meta.node.value, env).await?;
                        match meta.node.key.node.as_str() {
                            "status" => {
                                if let Value::Number(n) = &meta_val.value {
                                    status = Some(*n as u16);
                                }
                            }
                            "content_type" => {
                                if let Value::Text(s) = &meta_val.value {
                                    content_type = Some(s.clone());
                                }
                            }
                            _ => {} // ignore unknown keys
                        }
                    }
                    return Err(RuntimeError::GiveSignal(val, status, content_type));
                }

                Stmt::ExprStmt(expr) => {
                    self.eval_expr(expr, env).await?;
                }

                // ── Control flow ──────────────────────────────────────────────
                Stmt::When(when_block) => {
                    for clause in &when_block.clauses {
                        let pred = &clause.node.predicate.node;
                        let subject_val = env.lookup(&pred.subject.node)?;
                        let matches = match &pred.level.node {
                            ConfLevel::Sure(None) => subject_val.sure(),
                            ConfLevel::Sure(Some(t)) => subject_val.sure_above(*t as f32),
                            ConfLevel::Unsure => subject_val.unsure(),
                            ConfLevel::Unreliable => subject_val.unreliable(),
                            ConfLevel::Conflicted => subject_val.conflicted(),
                        };

                        if let Some(ref tracer) = self.tracer {
                            tracer.when_dispatch(
                                &pred.subject.node,
                                &format!("{:?}", pred.level.node),
                                matches,
                            );
                        }

                        if matches {
                            self.exec_stmt(&clause.node.body, env).await?;
                            return Ok(());
                        }
                    }
                    if let Some(else_clause) = &when_block.else_body {
                        if let Some(ref tracer) = self.tracer {
                            tracer.when_dispatch("_", "else", true);
                        }
                        self.exec_stmt(&else_clause.node.body, env).await?;
                    }
                }

                Stmt::IfElse(block) => {
                    let cond = self.eval_expr(&block.condition, env).await?;
                    if truthy(&cond) {
                        self.exec_stmts(&block.then_body, env).await?;
                    } else {
                        let mut handled = false;
                        for (cond_expr, body) in &block.else_ifs {
                            let c = self.eval_expr(cond_expr, env).await?;
                            if truthy(&c) {
                                self.exec_stmts(body, env).await?;
                                handled = true;
                                break;
                            }
                        }
                        if !handled {
                            if let Some(body) = &block.else_body {
                                self.exec_stmts(body, env).await?;
                            }
                        }
                    }
                }

                Stmt::Match(block) => {
                    let subject = self.eval_expr(&block.subject, env).await?;
                    for arm in &block.arms {
                        if let Some(bindings) = match_pattern(&arm.node.pattern, &subject) {
                            env.push_scope();
                            for (name, val) in bindings {
                                env.bind(&name, val);
                            }
                            self.exec_stmt(&arm.node.body, env).await?;
                            env.pop_scope();
                            return Ok(());
                        }
                    }
                }

                Stmt::For(for_loop) => {
                    let iterable = self.eval_expr(&for_loop.iterable, env).await?;
                    let items = match &iterable.value {
                        Value::Array(v) | Value::List(v) => v.clone(),
                        other => {
                            return Err(RuntimeError::TypeError {
                                expected: "Array or List".to_string(),
                                got: format!("{}", other),
                            })
                        }
                    };
                    for item in items {
                        tokio::task::consume_budget().await;
                        env.push_scope();
                        env.bind(&for_loop.binding.node, item);
                        match self.exec_stmts(&for_loop.body, env).await {
                            Ok(_) => {
                                env.pop_scope();
                            }
                            Err(e) => {
                                env.pop_scope();
                                return Err(e);
                            }
                        }
                    }
                }

                // ── Agent features (issue #11) ─────────────────────────────
                Stmt::Emit(name, args) => {
                    self.emit_named_args(&name.node, args, env).await?;
                }
                Stmt::TransitionTo(state) => {
                    Box::pin(self.exec_transition_to(state)).await?;
                }
                Stmt::StartTimer { name, context } => {
                    let ctx_val = match context {
                        Some(expr) => Some(self.eval_expr(expr, env).await?),
                        None => None,
                    };
                    if let Some(ref ctx_arc) = self.agent_context {
                        ctx_arc.lock().unwrap().timer_manager.start(&name.node)?;
                    } else {
                        return Err(RuntimeError::Unsupported(
                            "start timer outside agent".into(),
                        ));
                    }
                    if let Some(ref engine) = self.timer_engine {
                        engine
                            .lock()
                            .unwrap()
                            .start(&name.node, ctx_val)
                            .map_err(|e| RuntimeError::Unsupported(e.to_string()))?;
                    }
                }
                Stmt::CancelTimer { name, context } => {
                    let ctx_val = match context {
                        Some(expr) => Some(self.eval_expr(expr, env).await?),
                        None => None,
                    };
                    if let Some(ref ctx_arc) = self.agent_context {
                        ctx_arc.lock().unwrap().timer_manager.cancel(&name.node)?;
                    } else {
                        return Err(RuntimeError::Unsupported(
                            "cancel timer outside agent".into(),
                        ));
                    }
                    if let Some(ref engine) = self.timer_engine {
                        engine
                            .lock()
                            .unwrap()
                            .cancel(&name.node, &ctx_val)
                            .map_err(|e| RuntimeError::Unsupported(e.to_string()))?;
                    }
                }
                Stmt::ResetTimer(name) => {
                    if let Some(ref ctx_arc) = self.agent_context {
                        ctx_arc.lock().unwrap().timer_manager.reset(&name.node)?;
                    } else {
                        return Err(RuntimeError::Unsupported(
                            "reset timer outside agent".into(),
                        ));
                    }
                    if let Some(ref engine) = self.timer_engine {
                        engine
                            .lock()
                            .unwrap()
                            .reset(&name.node, None)
                            .map_err(|e| RuntimeError::Unsupported(e.to_string()))?;
                    }
                }
                Stmt::Forward(expr, target) => {
                    if let Some(ref ctx_arc) = self.agent_context {
                        let val = self.eval_expr(expr, env).await?;
                        let tgt = self.eval_expr(target, env).await?;
                        self.with_open_publish_gates(|| {
                            ctx_arc.lock().unwrap().event_sink.forwards.push((val, tgt));
                            Ok(())
                        })?;
                    } else {
                        return Err(RuntimeError::Unsupported("forward outside agent".into()));
                    }
                }
                Stmt::MemoryUpdate(field, idx, expr) => {
                    if let Some(ref ctx_arc) = self.agent_context {
                        let val = self.eval_expr(expr, env).await?;
                        if let Some(idx_expr) = idx {
                            // Array index update: memory.field[idx] = val
                            let idx_val = self.eval_expr(idx_expr, env).await?;
                            let i = match &idx_val.value {
                                Value::Number(n) => *n as usize,
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Number".into(),
                                        got: format!("{}", idx_val.value),
                                    })
                                }
                            };
                            let mut ctx = ctx_arc.lock().unwrap();
                            if let Some(arr_val) = ctx.memory.get(&field.node).cloned() {
                                match arr_val.value {
                                    Value::Array(mut items) => {
                                        if i >= items.len() {
                                            return Err(RuntimeError::IndexOutOfBounds {
                                                index: i,
                                                len: items.len(),
                                            });
                                        }
                                        items[i] = val.capped(idx_val.confidence);
                                        let confidence = min_confidence(&items);
                                        let updated = ConfidentValue::combined(
                                            Value::Array(items),
                                            confidence,
                                        );
                                        ctx.memory.set(&field.node, updated);
                                    }
                                    _ => {
                                        return Err(RuntimeError::TypeError {
                                            expected: "Array".into(),
                                            got: format!("{}", arr_val.value),
                                        })
                                    }
                                }
                            }
                        } else {
                            ctx_arc.lock().unwrap().memory.set(&field.node, val);
                        }
                        // Re-bind memory in env so subsequent reads see the update
                        let ctx = ctx_arc.lock().unwrap();
                        env.bind("memory", ctx.memory.to_record());
                        // Write-through for persistent memory (issue #57)
                        if self.memory_persistent {
                            if let (Some(ref storage), Some(ref name)) =
                                (&self.storage, &self.agent_name)
                            {
                                let key = format!("agent:{}:memory", name);
                                let json =
                                    ctx.memory.to_json().map_err(|e| RuntimeError::Storage {
                                        key: key.clone(),
                                        message: e.to_string(),
                                    })?;
                                if let Err(e) = storage.store(&key, &json) {
                                    let err = RuntimeError::Storage {
                                        key: key.clone(),
                                        message: e.to_string(),
                                    };
                                    if let Some(t) = self.tracer.as_ref() {
                                        t.storage_error(name, &key, &err.to_string());
                                    }
                                    return Err(err);
                                }
                            }
                        }
                    } else {
                        return Err(RuntimeError::Unsupported(
                            "memory update outside agent".into(),
                        ));
                    }
                }
                Stmt::Escalate(target) => {
                    if let Some(ref ctx_arc) = self.agent_context {
                        self.with_open_publish_gates(|| {
                            ctx_arc
                                .lock()
                                .unwrap()
                                .event_sink
                                .escalations
                                .push(target.node.clone());
                            Ok(())
                        })?;
                    } else {
                        return Err(RuntimeError::Unsupported("escalate outside agent".into()));
                    }
                }
                Stmt::Learn(source, category_expr) => {
                    if let Some(ref ctx_arc) = self.agent_context {
                        // Get shared knowledge store handle (clone Arc, release ctx lock)
                        let ks_arc = {
                            let ctx = ctx_arc.lock().unwrap();
                            ctx.knowledge_store.clone()
                        };
                        let ks_arc = ks_arc.ok_or_else(|| {
                            RuntimeError::Unsupported(
                                "learn requires agent with knowledge store".into(),
                            )
                        })?;

                        // Evaluate optional category expression
                        let category = if let Some(cat_expr) = category_expr {
                            let val = self.eval_expr(cat_expr, env).await?;
                            Some(format!("{}", val.value))
                        } else {
                            None
                        };

                        match &source.node {
                            LearnSource::Direct(expr) => {
                                let val = self.eval_expr(expr, env).await?;
                                let text = format!("{}", val.value);
                                let confidence = val.confidence;
                                let mut ks = ks_arc.lock().unwrap();
                                ks.learn_direct(&text, category.as_deref(), confidence)?;
                            }
                            LearnSource::FromInteraction(args) => {
                                let mut arg_vals = Vec::new();
                                for arg in args {
                                    let val = self.eval_expr(&arg.node.value, env).await?;
                                    arg_vals.push(val);
                                }
                                let question = arg_vals
                                    .first()
                                    .map(|v| format!("{}", v.value))
                                    .unwrap_or_default();
                                let answer = arg_vals
                                    .get(1)
                                    .map(|v| format!("{}", v.value))
                                    .unwrap_or_default();
                                let confidence = match arg_vals.get(2) {
                                    Some(v) => match &v.value {
                                        Value::Number(n) => Some(*n as f32),
                                        other => {
                                            return Err(RuntimeError::TypeError {
                                                expected: "Number".to_string(),
                                                got: executor_value_kind(other).to_string(),
                                            });
                                        }
                                    },
                                    None => arg_vals.get(1).and_then(|v| v.confidence),
                                };
                                let mut ks = ks_arc.lock().unwrap();
                                ks.learn_from_interaction(
                                    &question,
                                    &answer,
                                    confidence,
                                    category.as_deref(),
                                )?;
                            }
                            LearnSource::FromDocument(expr) => {
                                let val = self.eval_expr(expr, env).await?;
                                let path = format!("{}", val.value);
                                let file = self.resolve_path(std::path::Path::new(&path));
                                let mut ks = ks_arc.lock().unwrap();
                                ks.learn_from_document_at(&file, &path, category.clone())?;
                            }
                        }
                    } else {
                        return Err(RuntimeError::Unsupported("learn outside agent".into()));
                    }
                }

                Stmt::Spawn(spawn) => {
                    // The run may already be stopping: refuse before any side
                    // effect — no worktree, no state claim, no registration (#639).
                    let owner = self.run_owner.clone();
                    if owner.as_ref().is_some_and(|owner| owner.is_stopped()) {
                        return Err(spawn_refused());
                    }

                    // 1. Find agent declaration by template name
                    let template_name = &spawn.template.node;
                    let mut agent_decl: Option<AgentDecl> = None;
                    let mut states_decl: Option<StatesDecl> = None;

                    for item in &self.program.items {
                        match &item.node {
                            TopLevel::Agent(a) if a.name.node == *template_name => {
                                agent_decl = Some(a.as_ref().clone());
                            }
                            TopLevel::States(s) if states_decl.is_none() => {
                                // Collect states decls for lifecycle lookup
                                if let Some(ref ad) = agent_decl {
                                    if ad.lifecycle.as_ref().map(|l| &l.node) == Some(&s.name.node)
                                    {
                                        states_decl = Some(s.clone());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    let agent_decl = agent_decl.ok_or_else(|| {
                        RuntimeError::Unsupported(format!(
                            "spawn: no agent declaration found for '{}'",
                            template_name
                        ))
                    })?;

                    // Re-scan for states if we found the agent after states were processed
                    if states_decl.is_none() {
                        if let Some(ref lc) = agent_decl.lifecycle {
                            for item in &self.program.items {
                                if let TopLevel::States(s) = &item.node {
                                    if s.name.node == lc.node {
                                        states_decl = Some(s.clone());
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    // Refuse a filtered spawn that resolves to the spawning
                    // agent's own live store before evaluating the alias, the
                    // live state claim or any spawn option (plan decision 4):
                    // transfer would merge the parent's entries back into its
                    // own store, and a refused spawn must have no side effects.
                    // Only the spawning agent's store counts; a spawn from an
                    // endpoint or `fn main` has no parent store and stays
                    // allowed.
                    if spawn
                        .options
                        .iter()
                        .any(|opt| matches!(&opt.node, SpawnOption::KnowledgeFilter(_)))
                    {
                        if let Some(kd) = agent_decl.knowledge.as_ref() {
                            let parent_ks = self.agent_context.as_ref().and_then(|ctx| {
                                let ctx = ctx.lock().unwrap();
                                ctx.knowledge_store.clone()
                            });
                            let same_store = match parent_ks {
                                Some(ks) => {
                                    let store = ks.lock().unwrap();
                                    store.is_same_store(&kd.node)
                                }
                                None => false,
                            };
                            if same_store {
                                let (store_path, _) =
                                    crate::runtime::knowledge_store::resolve_store_config(&kd.node);
                                return Err(RuntimeError::Storage {
                                    key: store_path.clone(),
                                    message: format!(
                                        "spawn of '{}' with `with knowledge where` is refused: child and parent share knowledge store '{}'; drop `with knowledge where` (the child already sees every entry) or give the child its own store",
                                        agent_decl.name.node, store_path
                                    ),
                                });
                            }
                        }
                    }

                    // Identity (#601): state is keyed by declaration name, so a
                    // second live instance of a declaration that declares
                    // memory/states (or already has stored state) is rejected
                    // before it can restore or write anything.
                    let live_claim = if let Some(ref storage) = self.storage {
                        if crate::runtime::agent::declaration_has_shared_state(
                            storage,
                            &agent_decl,
                        )? {
                            Some(
                                crate::runtime::agent::LiveStateClaim::acquire(
                                    storage.clone(),
                                    &agent_decl.name.node,
                                )
                                .ok_or_else(|| {
                                    RuntimeError::DuplicateAgentState {
                                        agent: agent_decl.name.node.clone(),
                                    }
                                })?,
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    // 2. Evaluate alias (for registry name)
                    let instance_name = if let Some(ref alias_expr) = spawn.alias {
                        let val = self.eval_expr(alias_expr, env).await?;
                        format!("{}", val.value)
                    } else {
                        template_name.clone()
                    };

                    // 3. Process spawn options
                    let mut knowledge_category: Option<String> = None;
                    let mut confidence_cap: Option<f32> = None;
                    let mut memory_inits: Vec<(String, ConfidentValue)> = Vec::new();
                    let mut isolate_dir: Option<WorkDir> = None;

                    for opt in &spawn.options {
                        match &opt.node {
                            SpawnOption::KnowledgeFilter(expr) => {
                                let val = self.eval_expr(expr, env).await?;
                                match &val.value {
                                    Value::Text(s) => {
                                        knowledge_category = Some(s.clone());
                                    }
                                    _ => {
                                        return Err(RuntimeError::TypeError {
                                            expected: "Text".to_string(),
                                            got: format!("{}", val.value),
                                        });
                                    }
                                }
                            }
                            SpawnOption::ConfidenceCap(expr) => {
                                let val = self.eval_expr(expr, env).await?;
                                match &val.value {
                                    Value::Number(n) => {
                                        confidence_cap = Some(*n as f32);
                                    }
                                    _ => {
                                        return Err(RuntimeError::TypeError {
                                            expected: "Number".to_string(),
                                            got: format!("{}", val.value),
                                        });
                                    }
                                }
                            }
                            SpawnOption::MemoryInit(field, expr) => {
                                let val = self.eval_expr(expr, env).await?;
                                memory_inits.push((field.node.clone(), val));
                            }
                            SpawnOption::Isolate(iso) => {
                                let branch_val = self.eval_expr(&iso.branch, env).await?;
                                let branch = format!("{}", branch_val.value);
                                let worktree = crate::runtime::sandbox::create_worktree_for(
                                    &branch,
                                    owner.clone(),
                                )
                                .await
                                .map_err(|e| RuntimeError::FlowError(format!("isolate: {}", e)))?;
                                isolate_dir = Some(WorkDir::worktree(worktree));
                            }
                        }
                    }

                    // 4. Create the child agent process.
                    let child_project_id = agent_decl.knowledge.as_ref().and_then(|kd| {
                        crate::runtime::knowledge_store::resolve_store_config(&kd.node).1
                    });
                    let mut child_process = crate::runtime::agent::AgentProcess::new(
                        agent_decl,
                        states_decl.as_ref(),
                        self.providers.clone(),
                        self.tracer.clone(),
                        self.program.clone(),
                        self.storage.clone(),
                        self.instance_registry.clone(),
                        None,
                    )
                    .with_inbox_capacity(self.inbox_capacity);
                    if let Some(ref se) = self.skill_executor {
                        child_process = child_process.with_skill_executor(se.clone());
                    }
                    child_process = child_process.with_source_files(self.sources.clone());
                    // The worktree reaches the child before its startup error is
                    // read, so a process that fails startup still owns it and
                    // removes it on drop (#639).
                    if let Some(dir) = isolate_dir {
                        child_process = child_process.with_working_dir(dir);
                    } else if let Some(ref dir) = self.working_dir {
                        child_process = child_process.with_working_dir(dir.clone());
                    }
                    // Identity before subscription (plan decision 5): the child
                    // is admitted under the id the run owner and the bus both
                    // know (#639).
                    let instance_id = child_process.identity().instance_id;
                    let process_state = child_process.process_state();
                    child_process = child_process.with_identity_token();
                    if let Some(ref owner) = owner {
                        child_process = child_process.with_run_owner(owner.clone());
                    }
                    if let Some(claim) = live_claim {
                        child_process = child_process.with_live_claim(claim);
                    }
                    if let Some(err) = child_process.take_startup_error() {
                        return Err(err);
                    }

                    // 5. Transfer knowledge from parent to child
                    if let Some(ref cat) = knowledge_category {
                        // Get filtered entries from parent's knowledge store
                        let mut transferred_entries = Vec::new();
                        if let Some(ref ctx_arc) = self.agent_context {
                            let ks_arc = ctx_arc.lock().unwrap().knowledge_store.clone();
                            if let Some(ref ks_arc) = ks_arc {
                                let ks = ks_arc.lock().unwrap();
                                transferred_entries = ks.export_by_category(cat);
                            }
                        }

                        // Apply confidence cap (Principle I — Honesty)
                        let cap = confidence_cap.unwrap_or(1.0);
                        for entry in &mut transferred_entries {
                            entry.confidence = combine_confidence(entry.confidence, Some(cap));
                            entry.project_id = child_project_id.clone();
                            entry.source =
                                crate::runtime::knowledge_store::KnowledgeSource::AgentTransfer {
                                    source_agent: self
                                        .agent_name
                                        .clone()
                                        .unwrap_or_else(|| "unknown".to_string()),
                                };
                        }

                        // Merge into child's knowledge store
                        if !transferred_entries.is_empty() {
                            let child_ctx = child_process.context();
                            let child_ks = child_ctx.lock().unwrap().knowledge_store.clone();
                            if let Some(ref ks_arc) = child_ks {
                                let mut ks = ks_arc.lock().unwrap();
                                ks.merge_imported(transferred_entries)?;
                            }
                        }
                    }

                    // 6. Set initial memory values
                    for (field, val) in memory_inits {
                        let child_ctx = child_process.context();
                        let mut ctx = child_ctx.lock().unwrap();
                        ctx.memory.set(&field, val);
                    }

                    // 8. Admission (#639). Under a run owner the child is
                    // subscribed, registered, owned and started in one section:
                    // the registry write guard, then the bus write guard, then
                    // no suspension point at all (plan decision 6). A creator
                    // cancelled while waiting for either guard leaves nothing
                    // registered, subscribed or running behind, and everything
                    // the section admits can be stopped by the owner.
                    let alias = if instance_name != *template_name {
                        Some(instance_name.as_str())
                    } else {
                        None
                    };

                    let instance_id: Option<uuid::Uuid> = if let Some(owner) = owner {
                        // Every spawn shares the output buffer so child `say`
                        // lines land in the shared record (#437). Note: a
                        // detached child may print after `forge run` checks the
                        // buffer — the #437 warning only reflects output
                        // observed at fn-main completion.
                        let mut child_process = child_process
                            .with_shared_output(self.output.clone())
                            .with_stdout_echo(self.stdout_echo)
                            .with_cost_tracker_opt(self.cost_tracker.clone());

                        // a. Registry guard first, as the warded path does.
                        let mut reg = match self.instance_registry {
                            Some(ref ir) => Some(ir.write().await),
                            None => None,
                        };
                        // b. The stop may have begun while this waited for it.
                        if owner.is_stopped() {
                            return Err(spawn_refused());
                        }
                        // c. Then the bus guard, and check again: `stop` seals
                        // the owner before it takes the bus lock.
                        let mut bus_guard = match self.event_bus {
                            Some(ref bus) => Some(bus.write().await),
                            None => None,
                        };
                        if owner.is_stopped() {
                            return Err(spawn_refused());
                        }
                        // d. Subscribe with the instance id the registry will
                        // hold, so a stop can unsubscribe exactly this child.
                        if let (Some(bus), Some(guard)) =
                            (self.event_bus.as_ref(), bus_guard.as_mut())
                        {
                            child_process = child_process.subscribe_with_guard(bus, guard);
                        }
                        // e. Register and claim the child for the run.
                        if let Some(ref mut reg) = reg {
                            reg.register_with_id_with_state(
                                instance_id,
                                template_name,
                                alias,
                                process_state.clone(),
                            );
                        }
                        if !owner.own_instance(instance_id) {
                            if let Some(ref mut reg) = reg {
                                reg.unregister(&instance_id);
                            }
                            if let Some(ref mut guard) = bus_guard {
                                guard.unsubscribe_instance(&instance_id);
                            }
                            return Err(spawn_refused());
                        }
                        // f. Start it. From an agent handler the child runs as
                        // a background task the owner tracks, so the run can
                        // stop it and the `fn main` monitor still reads its
                        // result. From `fn main` there is no long-lived parent,
                        // so the child runs inline and `fn main` waits for it
                        // (#273); that instance stays registered on a normal
                        // return, as before.
                        child_process.arm_for_run();
                        if self.agent_context.is_some() {
                            let cleanup = InstanceCleanupGuard::new(
                                None,
                                self.event_bus.clone(),
                                Some(owner.clone()),
                                instance_id,
                            );
                            let terminal_registry = self.instance_registry.clone();
                            let handle = match owner.try_spawn(async move {
                                let cleanup = cleanup;
                                let mut child_process = child_process;
                                let result = child_process.run().await;
                                drop(child_process);
                                if result.as_ref().is_err_and(detached_terminal) {
                                    if let Some(registry) = terminal_registry {
                                        registry.write().await.unregister(&instance_id);
                                    }
                                }
                                cleanup.finish().await;
                                result
                            }) {
                                Some(handle) => handle,
                                None => {
                                    // A refused spawn keeps no claim on the id.
                                    if let Some(ref mut reg) = reg {
                                        reg.unregister(&instance_id);
                                    }
                                    if let Some(ref mut guard) = bus_guard {
                                        guard.unsubscribe_instance(&instance_id);
                                    }
                                    owner.forget_instance(&instance_id);
                                    return Err(spawn_refused());
                                }
                            };
                            // Track the handle in the shared registry (#546) so
                            // the `fn main` monitor and `System::start` can read
                            // its result. Children of this child share the same
                            // registry and the same owner, so descendants are
                            // covered too.
                            if let Some(ref mut reg) = reg {
                                reg.track_detached(Some(&owner), handle);
                            }
                        } else {
                            drop(reg);
                            drop(bus_guard);
                            child_process.run().await?;
                        }
                        Some(instance_id)
                    } else {
                        // No run owner (a direct `exec_stmts` caller): keep the
                        // previous behaviour exactly.
                        if let Some(ref bus) = self.event_bus {
                            child_process = child_process.with_event_bus(bus.clone()).await;
                        }
                        if self.agent_context.is_some() {
                            let child_process = child_process
                                .with_shared_output(self.output.clone())
                                .with_stdout_echo(self.stdout_echo)
                                .with_cost_tracker_opt(self.cost_tracker.clone());
                            // #623 decision 5: registration, spawn and tracking
                            // are one continuous section under a single registry
                            // write guard, with no suspension point inside it.
                            let mut registry = match self.instance_registry {
                                Some(ref ir) => Some(ir.write().await),
                                None => None,
                            };
                            let registered_id = registry.as_mut().map(|registry| {
                                registry.register_with_id_with_state(
                                    instance_id,
                                    template_name,
                                    alias,
                                    process_state.clone(),
                                )
                            });
                            let handle = tokio::spawn(async move {
                                let mut child_process = child_process;
                                child_process.run().await
                            });
                            if let Some(ref mut registry) = registry {
                                registry.track_detached(None, handle);
                            }
                            registered_id
                        } else {
                            let registered_id = if let Some(ref ir) = self.instance_registry {
                                let id = ir.write().await.register_with_id_with_state(
                                    instance_id,
                                    template_name,
                                    alias,
                                    process_state.clone(),
                                );
                                Some(id)
                            } else {
                                None
                            };
                            let mut child_process = child_process
                                .with_shared_output(self.output.clone())
                                .with_stdout_echo(self.stdout_echo)
                                .with_cost_tracker_opt(self.cost_tracker.clone());
                            child_process.run().await?;
                            registered_id
                        }
                    };

                    // 10. Bind instance UUID to variable if requested
                    if let Some(ref binding) = spawn.binding {
                        let uuid_str = instance_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "no-registry".to_string());
                        env.bind(
                            &binding.node,
                            ConfidentValue::deterministic(Value::Text(uuid_str)),
                        );
                    }
                }

                Stmt::Retire(retire) => {
                    // 1. Resolve target
                    let target_alias = if let Some(ref target_expr) = retire.target {
                        let val = self.eval_expr(target_expr, env).await?;
                        Some(format!("{}", val.value))
                    } else {
                        None
                    };

                    // 2. Export knowledge if requested (Principle VIII — Accountability)
                    if let Some(ref export_path_expr) = retire.knowledge_export {
                        let path_val = self.eval_expr(export_path_expr, env).await?;
                        let export_path = format!("{}", path_val.value);

                        if let Some(ref ctx_arc) = self.agent_context {
                            let ks_arc = ctx_arc.lock().unwrap().knowledge_store.clone();
                            if let Some(ref ks_arc) = ks_arc {
                                let entries = ks_arc.lock().unwrap().export_entries();
                                let agent_name = self
                                    .agent_name
                                    .clone()
                                    .unwrap_or_else(|| "unknown".to_string());

                                let schema = crate::portability::AgentSchema {
                                    fields: Vec::new(),
                                    knowledge_config: None,
                                };

                                let pkg = crate::portability::build_package(
                                    &agent_name,
                                    &agent_name,
                                    None,
                                    schema,
                                    entries,
                                );

                                let json = serde_json::to_string_pretty(&pkg).map_err(|e| {
                                    RuntimeError::FlowError(format!(
                                        "retire: failed to serialize knowledge: {}",
                                        e
                                    ))
                                })?;

                                // Not resolved against the worktree, which goes
                                // with the agent: the export has to outlive it.
                                std::fs::write(&export_path, json).map_err(|e| {
                                    RuntimeError::FlowError(format!(
                                        "retire: failed to write {}: {}",
                                        export_path, e
                                    ))
                                })?;
                            }
                        }
                    }

                    // 3. Ask the target to end like a plain retire, give it the
                    // stop limit, and only then cut it off. An agent naming
                    // itself retires through the RetireSignal propagation; a
                    // target that cannot be ended is an error and stays
                    // registered (#904).
                    if let Some(ref ir) = self.instance_registry {
                        if let Some(ref alias) = target_alias {
                            let found = ir.read().await.find_by_alias(alias);
                            if let Some(info) = found {
                                if self
                                    .identity
                                    .as_ref()
                                    .is_some_and(|id| id.instance_id == info.instance_id)
                                {
                                    return Err(RuntimeError::RetireSignal);
                                }
                                if info.process_state() != ProcessState::Ended {
                                    info.process_state.request_retire();
                                    let ended = tokio::time::timeout(
                                        crate::cli_signal::STOP_LIMIT,
                                        info.wait_settled(),
                                    )
                                    .await
                                    .is_ok();
                                    if !ended {
                                        info.process_state.request_cancel();
                                        let cut_off = tokio::time::timeout(
                                            crate::cli_signal::STOP_LIMIT,
                                            info.wait_settled(),
                                        )
                                        .await
                                        .is_ok();
                                        if !cut_off {
                                            return Err(RuntimeError::FlowError(format!(
                                                "retire: agent '{}' did not end after the stop limit and was not cut off",
                                                alias
                                            )));
                                        }
                                    }
                                }
                                ir.write().await.unregister(&info.instance_id);
                            }
                        }
                    }

                    // 4. Signal termination
                    return Err(RuntimeError::RetireSignal);
                }
            }
            Ok(())
        })
    }

    // ── Expression evaluation ─────────────────────────────────────────────────

    pub(crate) fn eval_expr<'a>(
        &'a self,
        expr: &'a Spanned<Expr>,
        env: &'a mut Env,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ConfidentValue, RuntimeError>> + Send + 'a>,
    > {
        let gated = ACTIVE_PUBLISH_GATES
            .try_with(|gates| !gates.is_empty())
            .unwrap_or(false);
        if !gated {
            return Box::pin(GrowStack(self.eval_expr_inner(expr, env)));
        }
        Box::pin(GrowStack(async move {
            match self.eval_expr_inner(expr, env).await {
                Err(error) if self.is_uncatchable(&error) => Err(error),
                result => {
                    check_publish_gates()?;
                    result
                }
            }
        }))
    }

    #[allow(clippy::manual_async_fn)]
    fn eval_expr_inner<'a>(
        &'a self,
        expr: &'a Spanned<Expr>,
        env: &'a mut Env,
    ) -> impl std::future::Future<Output = Result<ConfidentValue, RuntimeError>> + Send + 'a {
        async move {
            match &expr.node {
                Expr::NumberLit(n) => Ok(ConfidentValue::deterministic(Value::Number(*n))),

                Expr::BoolLit(b) => Ok(ConfidentValue::deterministic(Value::Bool(*b))),

                Expr::Ident(name) => {
                    match env.lookup(name) {
                        Ok(val) => Ok(val.clone()),
                        Err(_) if name.starts_with(|c: char| c.is_uppercase()) => {
                            // Uppercase unbound identifiers are type variants (e.g., Continue, Draw)
                            Ok(ConfidentValue::deterministic(Value::Text(name.clone())))
                        }
                        Err(e) => Err(e),
                    }
                }

                Expr::Template(parts) => {
                    let mut result = String::new();
                    let mut min_conf: Option<f32> = Some(1.0);
                    for part in parts {
                        match &part.node {
                            TemplatePart::Text(s) => result.push_str(s),
                            TemplatePart::Interp(inner_expr) => {
                                let val = self.eval_expr(inner_expr, env).await?;
                                min_conf = combine_confidence(min_conf, val.confidence);
                                result.push_str(&format!("{}", val.value));
                            }
                            TemplatePart::RawInterp(_) => {
                                // `{!expr}` is removed (#485); the checker rejects
                                // it, so the executor should never see one.
                                return Err(RuntimeError::Unsupported(
                                    "`{!expr}` raw interpolation was removed in v0.3; use `{expr}` (see CHANGELOG, #485)".to_string(),
                                ));
                            }
                        }
                    }
                    Ok(ConfidentValue::combined(Value::Text(result), min_conf))
                }

                Expr::ArrayLit(elems) => {
                    let mut items = Vec::new();
                    let mut min_conf: Option<f32> = Some(1.0);
                    for elem in elems {
                        let val = self.eval_expr(elem, env).await?;
                        min_conf = combine_confidence(min_conf, val.confidence);
                        items.push(val);
                    }
                    Ok(ConfidentValue::combined(Value::Array(items), min_conf))
                }

                Expr::Paren(inner) => self.eval_expr(inner, env).await,

                Expr::BinOp(..) => {
                    // Left-nested chain: evaluate the leftmost operand, then
                    // each right operand from innermost to outermost, applying
                    // its operator. Same order, confidence and errors as the
                    // recursive left fold, with no stack per term.
                    let (first, steps) = crate::ast::binop_chain(expr);
                    let mut acc = self.eval_expr(first, env).await?;
                    for (_, op, right) in steps {
                        let rval = self.eval_expr(right, env).await?;
                        let min_conf = combine_confidence(acc.confidence, rval.confidence);
                        let result = eval_binop(&acc.value, &op.node, &rval.value)?;
                        acc = ConfidentValue::combined(result, min_conf);
                    }
                    Ok(acc)
                }

                Expr::UnaryOp(op, inner) => {
                    let val = self.eval_expr(inner, env).await?;
                    let result = match (&op.node, &val.value) {
                        (UnaryOp::Neg, Value::Number(n)) => Value::Number(-n),
                        (UnaryOp::Not, Value::Bool(b)) => Value::Bool(!b),
                        (UnaryOp::Not, other) => Value::Bool(!truthy_val(other)),
                        (UnaryOp::Neg, other) => {
                            return Err(RuntimeError::TypeError {
                                expected: "Number".to_string(),
                                got: format!("{}", other),
                            })
                        }
                    };
                    Ok(ConfidentValue::combined(result, val.confidence))
                }

                // ── Access expressions ────────────────────────────────────────
                Expr::FieldAccess(obj_expr, field) => {
                    let obj = self.eval_expr(obj_expr, env).await?;
                    match (&obj.value, field.node.as_str()) {
                        // Array/List property accessors (no-arg methods as properties)
                        (Value::Array(v) | Value::List(v), f) if builtins::is_array_property(f) => {
                            match f {
                                "first" => Ok(v.first().cloned().unwrap_or(
                                    ConfidentValue::deterministic(Value::Unit)
                                        .capped(obj.confidence),
                                )),
                                "all_same" => {
                                    let same = if v.is_empty() {
                                        true
                                    } else {
                                        let first = &v[0].value;
                                        v.iter().all(|item| values_equal(&item.value, first))
                                    };
                                    Ok(ConfidentValue::deterministic(Value::Bool(same))
                                        .capped(obj.confidence))
                                }
                                _ => {
                                    Ok(ConfidentValue::deterministic(Value::Number(v.len() as f64))
                                        .capped(obj.confidence))
                                }
                            }
                        }
                        (Value::Text(s), f) if builtins::is_text_property(f) => {
                            Ok(ConfidentValue::deterministic(Value::Number(s.len() as f64))
                                .capped(obj.confidence))
                        }
                        // Record field access — transparently unwrap _type/_value wrapper
                        (Value::Record(fields), _) => {
                            // Direct field access
                            if let Some(val) = fields.get(&field.node) {
                                return Ok(val.clone());
                            }
                            // Check for wrapped custom type: { _type: "Name", _value: { fields... } }
                            if let Some(inner) = fields.get("_value") {
                                if let Value::Record(inner_fields) = &inner.value {
                                    if let Some(val) = inner_fields.get(&field.node) {
                                        return Ok(val.clone());
                                    }
                                }
                            }
                            Ok(ConfidentValue::deterministic(Value::Unit))
                        }
                        _ => Err(RuntimeError::TypeError {
                            expected: "Record".to_string(),
                            got: format!("{}", obj.value),
                        }),
                    }
                }

                Expr::Index(obj_expr, idx_expr) => {
                    let obj = self.eval_expr(obj_expr, env).await?;
                    let idx = self.eval_expr(idx_expr, env).await?;
                    match (&obj.value, &idx.value) {
                        (Value::Array(items) | Value::List(items), Value::Number(n)) => {
                            let i = *n as usize;
                            items
                                .get(i)
                                .cloned()
                                .map(|item| item.capped(idx.confidence))
                                .ok_or(RuntimeError::IndexOutOfBounds {
                                    index: i,
                                    len: items.len(),
                                })
                        }
                        (Value::Record(fields), Value::Text(key)) => Ok(fields
                            .get(key)
                            .cloned()
                            .map(|value| value.capped(idx.confidence))
                            .unwrap_or_else(|| {
                                ConfidentValue::deterministic(Value::Text(String::new()))
                                    .capped(idx.confidence)
                            })),
                        _ => Err(RuntimeError::TypeError {
                            expected: "Array[Number] or Record[Text]".to_string(),
                            got: format!("{}[{}]", obj.value, idx.value),
                        }),
                    }
                }

                Expr::MethodCall(obj_expr, method, args) => {
                    let ns_call = match &obj_expr.node {
                        Expr::Ident(ns) => {
                            builtins::namespace_call(ns, &method.node, env.lookup(ns).is_ok())
                        }
                        _ => None,
                    };
                    if let (Some(builtins::NamespaceCall::Unknown), Expr::Ident(ns)) =
                        (ns_call, &obj_expr.node)
                    {
                        return Err(RuntimeError::UnknownFunction {
                            name: format!("{}.{}", ns, method.node),
                        });
                    }
                    // knowledge.query / knowledge.list / knowledge.open /
                    // knowledge.supersede — capability calls parsed as method
                    // calls on the contextual namespace.
                    if let Some((spec, call_args)) = expr.node.knowledge_call() {
                        return Box::pin(
                            self.dispatch_knowledge_call(spec, call_args, expr.span, env),
                        )
                        .await;
                    }

                    // env.get(name, default) — read an environment variable with fallback.
                    // See issue #251 (part of epic #249).
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if ns == "env" && method.node == "get" {
                            let mut arg_vals = Vec::new();
                            for arg in args {
                                arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                            }
                            let name = arg_vals
                                .first()
                                .map(|v| format!("{}", v.value))
                                .unwrap_or_default();
                            let default = arg_vals
                                .get(1)
                                .map(|v| format!("{}", v.value))
                                .unwrap_or_default();
                            let value = std::env::var(&name).unwrap_or_else(|_| default.clone());
                            return Ok(ConfidentValue::deterministic(Value::Text(value)));
                        }
                    }

                    // Built-in capabilities (file, structured-data and text
                    // transforms). Dispatch goes through a Box::pin'd helper
                    // so the arg-eval loop's future is heap-allocated rather
                    // than merged into eval_expr's combined state machine.
                    // Inlining bloated the state machine enough to overflow
                    // the Windows 1 MiB default stack on the wiki docgen flow
                    // (six parallel reason() stages).
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if matches!(
                            (ns.as_str(), method.node.as_str()),
                            ("file", "read")
                                | ("file", "write")
                                | ("toml", "parse")
                                | ("json", "parse")
                                | ("text", "to_number")
                                | ("text", "replace")
                        ) {
                            return Box::pin(self.dispatch_builtin(
                                ns.as_str(),
                                method.node.as_str(),
                                args,
                                env,
                            ))
                            .await;
                        }
                    }

                    // text.short_id() — 8-char lowercase hex prefix of a v4
                    // UUID. Added for T8.5 (#360): used to suffix dev-cycle
                    // workdirs so two concurrent invocations with the same
                    // {repo_slug}/{issue_id} can't collide on disk. ~16M
                    // distinct values per (repo, issue) pair — adequate for
                    // a single-host swarm; never load-bearing for security.
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if ns == "text" && method.node == "short_id" {
                            let id = uuid::Uuid::new_v4().simple().to_string();
                            let short = id[..8].to_string();
                            return Ok(ConfidentValue::deterministic(Value::Text(short)));
                        }
                    }

                    // proc.exit(code) — signal process exit. See issue #258.
                    // Raises RuntimeError::Exit, which the generated CLI dispatch
                    // (src/build.rs) translates to std::process::exit(code). Non-CLI
                    // contexts propagate the error like any other uncaught signal.
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if ns == "proc" && method.node == "exit" {
                            let mut arg_vals = Vec::new();
                            for arg in args {
                                arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                            }
                            let code = match arg_vals.first().map(|v| &v.value) {
                                Some(Value::Number(n)) => {
                                    // Clamp to conventional Unix exit-code range.
                                    (n.trunc() as i64).clamp(0, 255) as i32
                                }
                                _ => 1,
                            };
                            return Err(RuntimeError::Exit(code));
                        }
                    }

                    // web.fetch() / web.post() — built-in HTTP client capabilities
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if ns == "web" && builtins::namespace_has_member("web", &method.node) {
                            let mut arg_vals = Vec::new();
                            for arg in args {
                                arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                            }
                            let web_config = self.config.as_ref().and_then(|c| c.web.as_ref());
                            let client =
                                crate::runtime::http_client::ForgeHttpClient::new(web_config);
                            match method.node.as_str() {
                                "fetch" => {
                                    let url = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    match client.fetch(&url).await {
                                        Ok(body) => {
                                            return Ok(ConfidentValue::deterministic(Value::Text(
                                                body,
                                            )));
                                        }
                                        Err(e) => {
                                            return Err(RuntimeError::FlowError(e));
                                        }
                                    }
                                }
                                "post" => {
                                    let url = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    let body = arg_vals
                                        .get(1)
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    match client.post(&url, &body).await {
                                        Ok(resp) => {
                                            return Ok(ConfidentValue::deterministic(Value::Text(
                                                resp,
                                            )));
                                        }
                                        Err(e) => {
                                            return Err(RuntimeError::FlowError(e));
                                        }
                                    }
                                }
                                other => {
                                    return Err(RuntimeError::UnknownFunction {
                                        name: format!("web.{}", other),
                                    });
                                }
                            }
                        }
                    }

                    // data.store() / data.get() / data.list() / data.delete() — KV persistence
                    if let Expr::Ident(ref ns) = obj_expr.node {
                        if ns == "data" && builtins::namespace_has_member("data", &method.node) {
                            let mut arg_vals = Vec::new();
                            for arg in args {
                                arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                            }
                            // When no storage is attached (e.g., lightweight server
                            // setups or tests without an attached redb), data.* degrades
                            // gracefully: get/list return empty, store/delete are no-ops.
                            // This lets endpoints like /api/status that fall back on
                            // `if raw == ""` keep working in any runtime configuration.
                            let storage = self.storage.as_ref();
                            match method.node.as_str() {
                                "store" => {
                                    if let Some(storage) = storage {
                                        let key = arg_vals
                                            .first()
                                            .map(|v| format!("{}", v.value))
                                            .unwrap_or_default();
                                        let value = arg_vals
                                            .get(1)
                                            .map(|v| format!("{}", v.value))
                                            .unwrap_or_default();
                                        storage.store(&key, &value).map_err(|e| {
                                            RuntimeError::FlowError(format!("data.store: {e}"))
                                        })?;
                                    }
                                    return Ok(ConfidentValue::deterministic(Value::Unit));
                                }
                                "get" => {
                                    let key = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    match storage {
                                        Some(storage) => match storage.get(&key) {
                                            Ok(Some(val)) => {
                                                return Ok(ConfidentValue::deterministic(
                                                    Value::Text(val),
                                                ));
                                            }
                                            // Missing key → empty string so callers can
                                            // use `if raw == ""` to detect absence.
                                            Ok(None) => {
                                                return Ok(ConfidentValue::deterministic(
                                                    Value::Text(String::new()),
                                                ));
                                            }
                                            Err(e) => {
                                                return Err(RuntimeError::FlowError(format!(
                                                    "data.get: {e}"
                                                )));
                                            }
                                        },
                                        // No storage attached → same semantics as missing key.
                                        None => {
                                            return Ok(ConfidentValue::deterministic(Value::Text(
                                                String::new(),
                                            )));
                                        }
                                    }
                                }
                                "list" => {
                                    let prefix = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    match storage {
                                        Some(storage) => match storage.list(&prefix) {
                                            Ok(keys) => {
                                                let items = keys
                                                    .into_iter()
                                                    .map(|k| {
                                                        ConfidentValue::deterministic(Value::Text(
                                                            k,
                                                        ))
                                                    })
                                                    .collect();
                                                return Ok(ConfidentValue::deterministic(
                                                    Value::Array(items),
                                                ));
                                            }
                                            Err(e) => {
                                                return Err(RuntimeError::FlowError(format!(
                                                    "data.list: {e}"
                                                )));
                                            }
                                        },
                                        None => {
                                            return Ok(ConfidentValue::deterministic(
                                                Value::Array(Vec::new()),
                                            ));
                                        }
                                    }
                                }
                                "delete" => {
                                    if let Some(storage) = storage {
                                        let key = arg_vals
                                            .first()
                                            .map(|v| format!("{}", v.value))
                                            .unwrap_or_default();
                                        storage.delete(&key).map_err(|e| {
                                            RuntimeError::FlowError(format!("data.delete: {e}"))
                                        })?;
                                    }
                                    return Ok(ConfidentValue::deterministic(Value::Unit));
                                }
                                "embed" => {
                                    let content = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    let provider = self.embedding_provider.as_ref().ok_or_else(|| {
                                        RuntimeError::Unsupported(
                                            "data.embed requires [embeddings] configuration in forge.config.toml".to_string(),
                                        )
                                    })?;
                                    let vi = self.vector_index.as_ref().ok_or_else(|| {
                                        RuntimeError::Unsupported(
                                            "data.embed requires [embeddings] configuration"
                                                .to_string(),
                                        )
                                    })?;

                                    let req = crate::llm::EmbeddingRequest {
                                        texts: vec![content.clone()],
                                        model: None,
                                    };
                                    self.ensure_embedding_budget()?;
                                    let request_id = Tracer::new_request_id();
                                    if let Some(ref tracer) = self.tracer {
                                        tracer.llm_request(&request_id, "embed", &content);
                                    }
                                    let resp = provider.embed(req).await.map_err(|e| {
                                        RuntimeError::FlowError(format!("data.embed: {e}"))
                                    })?;
                                    // Trace the response first, then record usage so a
                                    // crossing budget event follows it (#602).
                                    if let Some(ref tracer) = self.tracer {
                                        tracer.llm_response(&LLMResponseInfo {
                                            request_id: &request_id,
                                            operation: "embed",
                                            provider: provider.name(),
                                            model: &resp.model_used,
                                            tokens_in: resp.tokens_used,
                                            tokens_out: 0,
                                            cost_usd: resp.cost_usd,
                                            confidence: AnswerConfidence::measured(1.0),
                                            agent_name: self.agent_name.as_deref(),
                                            phase: None,
                                        });
                                    }
                                    let usage =
                                        self.track_usage(resp.tokens_used, 0, resp.cost_usd);
                                    usage?;
                                    let embedding =
                                        resp.embeddings.into_iter().next().ok_or_else(|| {
                                            RuntimeError::FlowError(
                                                "data.embed: no embedding returned".to_string(),
                                            )
                                        })?;

                                    // Generate a unique ID
                                    let id = format!("emb_{:x}", {
                                        use std::collections::hash_map::DefaultHasher;
                                        use std::hash::{Hash, Hasher};
                                        let mut h = DefaultHasher::new();
                                        content.hash(&mut h);
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .unwrap_or_default()
                                            .as_nanos()
                                            .hash(&mut h);
                                        h.finish()
                                    });

                                    vi.lock()
                                        .await
                                        .insert(
                                            &id,
                                            &content,
                                            embedding,
                                            std::collections::HashMap::new(),
                                        )
                                        .map_err(|e| match e {
                                            RuntimeError::FlowError(message) => {
                                                RuntimeError::FlowError(format!(
                                                    "data.embed: {message}"
                                                ))
                                            }
                                            other => other,
                                        })?;

                                    return Ok(ConfidentValue::deterministic(Value::Text(id)));
                                }
                                "search" => {
                                    let query = arg_vals
                                        .first()
                                        .map(|v| format!("{}", v.value))
                                        .unwrap_or_default();
                                    let top_k = arg_vals
                                        .get(1)
                                        .and_then(|v| match &v.value {
                                            Value::Number(n) => Some(*n as usize),
                                            _ => None,
                                        })
                                        .unwrap_or(5);

                                    let provider = self.embedding_provider.as_ref().ok_or_else(|| {
                                        RuntimeError::Unsupported(
                                            "data.search requires [embeddings] configuration in forge.config.toml".to_string(),
                                        )
                                    })?;
                                    let vi = self.vector_index.as_ref().ok_or_else(|| {
                                        RuntimeError::Unsupported(
                                            "data.search requires [embeddings] configuration"
                                                .to_string(),
                                        )
                                    })?;

                                    // Embed the query
                                    let req = crate::llm::EmbeddingRequest {
                                        texts: vec![query.clone()],
                                        model: None,
                                    };
                                    self.ensure_embedding_budget()?;
                                    let request_id = Tracer::new_request_id();
                                    if let Some(ref tracer) = self.tracer {
                                        tracer.llm_request(&request_id, "search", &query);
                                    }
                                    let resp = provider.embed(req).await.map_err(|e| {
                                        RuntimeError::FlowError(format!("data.search: {e}"))
                                    })?;
                                    let query_embedding = resp.embeddings.into_iter().next();
                                    let accounting = SearchAccounting {
                                        executor: self,
                                        request_id: &request_id,
                                        provider: provider.name(),
                                        model: &resp.model_used,
                                        tokens_in: resp.tokens_used,
                                        cost_usd: resp.cost_usd,
                                        settled: false,
                                    };
                                    let has_embedding = query_embedding.is_some();
                                    let (results, best_score) =
                                        if let Some(query_embedding) = query_embedding {
                                            let results =
                                                vi.lock().await.search(&query_embedding, top_k);
                                            let best_score =
                                                results.first().map(|r| r.score).unwrap_or(0.0);
                                            (results, best_score)
                                        } else {
                                            (Vec::new(), 0.0)
                                        };

                                    accounting.settle(best_score)?;
                                    if !has_embedding {
                                        return Err(RuntimeError::FlowError(
                                            "data.search: no embedding returned".to_string(),
                                        ));
                                    }

                                    let items: Vec<ConfidentValue> = results
                                        .into_iter()
                                        .map(|r| {
                                            let mut fields = HashMap::new();
                                            fields.insert(
                                                "id".into(),
                                                ConfidentValue::deterministic(Value::Text(r.id)),
                                            );
                                            fields.insert(
                                                "content".into(),
                                                ConfidentValue::deterministic(Value::Text(
                                                    r.content,
                                                )),
                                            );
                                            fields.insert(
                                                "score".into(),
                                                ConfidentValue::deterministic(Value::Number(
                                                    r.score as f64,
                                                )),
                                            );
                                            ConfidentValue::deterministic(Value::Record(fields))
                                        })
                                        .collect();

                                    // Confidence derived from best cosine similarity score
                                    return Ok(ConfidentValue::derived(
                                        Value::List(items),
                                        Some(best_score),
                                    ));
                                }
                                other => {
                                    return Err(RuntimeError::UnknownFunction {
                                        name: format!("data.{}", other),
                                    });
                                }
                            }
                        }
                    }

                    // skill.namespace.method() dispatch — issue #40
                    if let Expr::FieldAccess(inner, namespace) = &obj_expr.node {
                        if let Expr::Ident(ref prefix) = inner.node {
                            if prefix == "skill" {
                                if let Some(ref skill_executor) = self.skill_executor {
                                    let skill_name = namespace.node.clone();
                                    let method_name = method.node.clone();
                                    let mut arg_map = std::collections::HashMap::new();
                                    for arg in args {
                                        let val = self.eval_expr(&arg.node.value, env).await?;
                                        let key = arg
                                            .node
                                            .label
                                            .as_ref()
                                            .map(|l| l.node.clone())
                                            .unwrap_or_else(|| format!("_{}", arg_map.len()));
                                        arg_map.insert(key, val);
                                    }
                                    // #375: a failing skill must not crash the handler. Demote
                                    // SkillError to a zero-confidence ConfidentValue so that
                                    // `when sure / else` dispatch routes failure through
                                    // `else`, mirroring `reason`/`classify` semantics. A budget
                                    // error is never demoted into application failure (#602).
                                    let result = skill_executor
                                        .execute_with_tracer(
                                            &skill_name,
                                            &method_name,
                                            &arg_map,
                                            self.tracer.as_ref(),
                                            self.run_owner(),
                                            self.working_dir.as_deref(),
                                        )
                                        .await;
                                    return match result {
                                        Ok(val) => Ok(val),
                                        Err(crate::runtime::skill::SkillError::Budget(e)) => {
                                            let Some(ref tracker) = self.cost_tracker else {
                                                return match e {
                                                        crate::llm::cost_tracker::BudgetError::Exceeded {
                                                            spent,
                                                            budget,
                                                        } => Err(RuntimeError::BudgetExceeded {
                                                            spent,
                                                            budget,
                                                        }),
                                                    };
                                            };
                                            Err(Self::budget_runtime_error(tracker))
                                        }
                                        Err(e) => Ok(ConfidentValue::from_skill_error(format!(
                                            "skill.{}.{}: {}",
                                            skill_name, method_name, e
                                        ))),
                                    };
                                } else {
                                    return Err(RuntimeError::Unsupported(
                                        "skill calls require a skill executor — configure [skills] in forge.config.toml".to_string(),
                                    ));
                                }
                            }
                        }
                    }

                    // Pool .send() interception — pools are declarations, not runtime values
                    if method.node == "send" {
                        if let Expr::Ident(ref name) = obj_expr.node {
                            if let Some(pool_decl) = self.pool_map.get(name).cloned() {
                                let mut arg_vals = Vec::new();
                                for arg in args {
                                    arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                                }
                                let event = arg_vals
                                    .first()
                                    .map(|v| format!("{}", v.value))
                                    .unwrap_or_else(|| "default".to_string());
                                let payload: Vec<ConfidentValue> =
                                    arg_vals.into_iter().skip(1).collect();

                                let pool = crate::runtime::pool::PoolExecutor::new(
                                    pool_decl,
                                    &self.program,
                                    self.providers.clone(),
                                    self.tracer.clone(),
                                )?
                                .with_shared_output(self.output.clone())
                                .with_stdout_echo(self.stdout_echo)
                                .with_cost_tracker_opt(self.cost_tracker.clone())
                                .with_instance_registry_opt(self.instance_registry.clone())
                                .with_run_owner_opt(self.run_owner().cloned())
                                .with_skill_executor_opt(self.skill_executor.clone())
                                .with_call_depth(self.current_call_depth())
                                .with_source_opt(self.sources.clone())
                                .with_working_dir_opt(self.working_dir.clone());
                                return pool.send(&event, payload).await;
                            }
                        }
                    }

                    let obj = self.eval_expr(obj_expr, env).await?;
                    if !builtins::is_value_method(&method.node) {
                        return Err(RuntimeError::UnknownMethod {
                            name: runtime_method_call_label(obj_expr, &method.node),
                        });
                    }
                    let (result, max_conf) = match method.node.as_str() {
                        "len" | "count" => {
                            let len = match &obj.value {
                                Value::Array(v) | Value::List(v) => v.len(),
                                Value::Text(s) => s.len(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Array, List, or Text".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            (
                                ConfidentValue::deterministic(Value::Number(len as f64)),
                                obj.confidence,
                            )
                        }
                        "contains" | "any" => {
                            if args.is_empty() {
                                return Err(RuntimeError::TypeError {
                                    expected: "1 argument".to_string(),
                                    got: "0 arguments".to_string(),
                                });
                            }
                            let needle = self.eval_expr(&args[0].node.value, env).await?;
                            let found = match &obj.value {
                                Value::Array(v) | Value::List(v) => v
                                    .iter()
                                    .any(|item| values_equal(&item.value, &needle.value)),
                                Value::Text(s) => {
                                    if let Value::Text(needle_s) = &needle.value {
                                        s.contains(needle_s.as_str())
                                    } else {
                                        false
                                    }
                                }
                                _ => false,
                            };
                            (
                                ConfidentValue::deterministic(Value::Bool(found)),
                                combine_confidence(obj.confidence, needle.confidence),
                            )
                        }
                        "all_same" => {
                            let same = match &obj.value {
                                Value::Array(v) | Value::List(v) => {
                                    if v.is_empty() {
                                        true
                                    } else {
                                        let first = &v[0].value;
                                        v.iter().all(|item| values_equal(&item.value, first))
                                    }
                                }
                                _ => false,
                            };
                            (
                                ConfidentValue::deterministic(Value::Bool(same)),
                                obj.confidence,
                            )
                        }
                        "first" => {
                            return match &obj.value {
                                Value::Array(v) | Value::List(v) => {
                                    Ok(v.first().cloned().unwrap_or(
                                        ConfidentValue::deterministic(Value::Unit)
                                            .capped(obj.confidence),
                                    ))
                                }
                                _ => Err(RuntimeError::TypeError {
                                    expected: "Array or List".to_string(),
                                    got: format!("{}", obj.value),
                                }),
                            };
                        }
                        "none" => {
                            if args.is_empty() {
                                return Err(RuntimeError::TypeError {
                                    expected: "1 argument".to_string(),
                                    got: "0 arguments".to_string(),
                                });
                            }
                            let needle = self.eval_expr(&args[0].node.value, env).await?;
                            let none = match &obj.value {
                                Value::Array(v) | Value::List(v) => !v
                                    .iter()
                                    .any(|item| values_equal(&item.value, &needle.value)),
                                _ => true,
                            };
                            (
                                ConfidentValue::deterministic(Value::Bool(none)),
                                combine_confidence(obj.confidence, needle.confidence),
                            )
                        }
                        "lower" => {
                            let text = match &obj.value {
                                Value::Text(s) => s.to_lowercase(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            (
                                ConfidentValue::deterministic(Value::Text(text)),
                                obj.confidence,
                            )
                        }
                        "upper" => {
                            let text = match &obj.value {
                                Value::Text(s) => s.to_uppercase(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            (
                                ConfidentValue::deterministic(Value::Text(text)),
                                obj.confidence,
                            )
                        }
                        "trim" => {
                            let text = match &obj.value {
                                Value::Text(s) => s.trim().to_string(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            (
                                ConfidentValue::deterministic(Value::Text(text)),
                                obj.confidence,
                            )
                        }
                        "split" => {
                            if args.len() != 1 {
                                return Err(RuntimeError::TypeError {
                                    expected: "1 argument".to_string(),
                                    got: format!("{} arguments", args.len()),
                                });
                            }
                            let delim_val = self.eval_expr(&args[0].node.value, env).await?;
                            let delimiter = match &delim_val.value {
                                Value::Text(s) => s.clone(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text delimiter".to_string(),
                                        got: format!("{}", delim_val.value),
                                    })
                                }
                            };
                            let text = match &obj.value {
                                Value::Text(s) => s.as_str(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            let parts: Vec<ConfidentValue> = text
                                .split(&delimiter)
                                .map(|part| {
                                    ConfidentValue::deterministic(Value::Text(part.to_string()))
                                })
                                .collect();
                            (
                                ConfidentValue::deterministic(Value::Array(parts)),
                                combine_confidence(obj.confidence, delim_val.confidence),
                            )
                        }
                        "join" => {
                            if args.len() != 1 {
                                return Err(RuntimeError::TypeError {
                                    expected: "1 argument".to_string(),
                                    got: format!("{} arguments", args.len()),
                                });
                            }
                            let delim_val = self.eval_expr(&args[0].node.value, env).await?;
                            let delimiter = match &delim_val.value {
                                Value::Text(s) => s.clone(),
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Text delimiter".to_string(),
                                        got: format!("{}", delim_val.value),
                                    })
                                }
                            };
                            let items = match &obj.value {
                                Value::Array(v) | Value::List(v) => v,
                                _ => {
                                    return Err(RuntimeError::TypeError {
                                        expected: "Array or List".to_string(),
                                        got: format!("{}", obj.value),
                                    })
                                }
                            };
                            let joined: String = items
                                .iter()
                                .map(|item| format!("{}", item.value))
                                .collect::<Vec<_>>()
                                .join(&delimiter);
                            (
                                ConfidentValue::deterministic(Value::Text(joined)),
                                combine_confidence(
                                    combine_confidence(obj.confidence, delim_val.confidence),
                                    min_confidence(items.iter()),
                                ),
                            )
                        }
                        other => {
                            return Err(RuntimeError::UnknownMethod {
                                name: runtime_method_call_label(obj_expr, other),
                            })
                        }
                    };
                    Ok(result.capped(max_conf))
                }

                Expr::TypeAccess(type_name, variant) => {
                    if matches!(type_name.node, TypeName::AgentResult) && variant.node == "default"
                    {
                        return Ok(ConfidentValue::default_agent_result());
                    }
                    Ok(ConfidentValue::deterministic(Value::Text(
                        variant.node.clone(),
                    )))
                }

                Expr::GlobAccess(inner) => self.eval_expr(inner, env).await,

                // ── Calls ─────────────────────────────────────────────────────
                Expr::Call(call) => {
                    let name = &call.name.node;
                    let mut arg_vals = Vec::new();
                    for arg in &call.args {
                        arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                    }

                    if let Some(task_decl) = self.task_map.get(name).cloned() {
                        let arg_vals = Self::bind_call_values(
                            name,
                            &task_decl.needs,
                            &call.args,
                            arg_vals,
                            call.name.span,
                        )?;
                        self.call_task_at(&task_decl, arg_vals, call.name.span)
                            .await
                    } else if let Some(pure_decl) = self.pure_map.get(name).cloned() {
                        let arg_vals = Self::bind_call_values(
                            name,
                            &pure_decl.needs,
                            &call.args,
                            arg_vals,
                            call.name.span,
                        )?;
                        self.call_pure_at(&pure_decl, arg_vals, call.name.span)
                            .await
                    } else if let Some(flow_decl) = self.flow_map.get(name).cloned() {
                        let arg_vals = Self::bind_call_values(
                            name,
                            &flow_decl.needs,
                            &call.args,
                            arg_vals,
                            call.name.span,
                        )?;
                        self.call_flow_at(&flow_decl, arg_vals, call.name.span)
                            .await
                    } else if let Some(pool_decl) = self.pool_map.get(name).cloned() {
                        let pool = crate::runtime::pool::PoolExecutor::new(
                            pool_decl,
                            &self.program,
                            self.providers.clone(),
                            self.tracer.clone(),
                        )?
                        .with_shared_output(self.output.clone())
                        .with_stdout_echo(self.stdout_echo)
                        .with_cost_tracker_opt(self.cost_tracker.clone())
                        .with_instance_registry_opt(self.instance_registry.clone())
                        .with_run_owner_opt(self.run_owner().cloned())
                        .with_skill_executor_opt(self.skill_executor.clone())
                        .with_call_depth(self.current_call_depth())
                        .with_source_opt(self.sources.clone())
                        .with_working_dir_opt(self.working_dir.clone());
                        let event = arg_vals
                            .first()
                            .map(|v| format!("{}", v.value))
                            .unwrap_or_else(|| "default".to_string());
                        let payload: Vec<ConfidentValue> = arg_vals.into_iter().skip(1).collect();
                        pool.send(&event, payload).await
                    } else if name.starts_with(|c: char| c.is_uppercase()) {
                        // Uppercase names not in task/pure/flow/pool maps are type constructors
                        let mut fields = HashMap::new();
                        let mut min_conf: Option<f32> = Some(1.0);
                        for (i, (arg, val)) in call.args.iter().zip(arg_vals).enumerate() {
                            min_conf = combine_confidence(min_conf, val.confidence);
                            let key = arg
                                .node
                                .label
                                .as_ref()
                                .map(|l| l.node.clone())
                                .unwrap_or_else(|| format!("_{}", i));
                            fields.insert(key, val);
                        }
                        if fields.is_empty() {
                            // No-arg variant: just a tag
                            Ok(ConfidentValue::deterministic(Value::Text(name.clone())))
                        } else {
                            // With args: Record tagged by position or label
                            // Wrap in an outer record with the type name for match dispatch
                            let inner = ConfidentValue::deterministic(Value::Record(fields));
                            let mut wrapper = HashMap::new();
                            wrapper.insert(
                                "_type".to_string(),
                                ConfidentValue::deterministic(Value::Text(name.clone())),
                            );
                            wrapper.insert("_value".to_string(), inner);
                            Ok(ConfidentValue::combined(Value::Record(wrapper), min_conf))
                        }
                    } else if name == "winning_lines" {
                        // Built-in: returns the 8 triplets for tic-tac-toe win detection
                        let board = arg_vals
                            .into_iter()
                            .next()
                            .unwrap_or(ConfidentValue::deterministic(Value::Unit));
                        let cells = match &board.value {
                            Value::Array(v) | Value::List(v) => v.clone(),
                            _ => {
                                return Err(RuntimeError::TypeError {
                                    expected: "Array[9]".to_string(),
                                    got: format!("{}", board.value),
                                })
                            }
                        };
                        let indices: &[&[usize]] = &[
                            &[0, 1, 2],
                            &[3, 4, 5],
                            &[6, 7, 8], // rows
                            &[0, 3, 6],
                            &[1, 4, 7],
                            &[2, 5, 8], // cols
                            &[0, 4, 8],
                            &[2, 4, 6], // diags
                        ];
                        let lines: Vec<ConfidentValue> = indices
                            .iter()
                            .map(|idx| {
                                let line: Vec<ConfidentValue> = idx
                                    .iter()
                                    .map(|&i| {
                                        cells.get(i).cloned().unwrap_or(
                                            ConfidentValue::deterministic(Value::Text(
                                                "_".to_string(),
                                            )),
                                        )
                                    })
                                    .collect();
                                let confidence = min_confidence(&line);
                                ConfidentValue::combined(
                                    Value::Array(line),
                                    combine_confidence(board.confidence, confidence),
                                )
                            })
                            .collect();
                        let confidence =
                            combine_confidence(board.confidence, min_confidence(&lines));
                        Ok(ConfidentValue::combined(Value::Array(lines), confidence))
                    } else {
                        Err(RuntimeError::NotCallable { name: name.clone() })
                    }
                }

                Expr::Constructor(ctor) => {
                    let mut fields = HashMap::new();
                    let mut min_conf: Option<f32> = Some(1.0);
                    for (i, arg) in ctor.args.iter().enumerate() {
                        let val = self.eval_expr(&arg.node.value, env).await?;
                        min_conf = combine_confidence(min_conf, val.confidence);
                        let key = arg
                            .node
                            .label
                            .as_ref()
                            .map(|l| l.node.clone())
                            .unwrap_or_else(|| format!("_{}", i));
                        fields.insert(key, val);
                    }
                    // AgentResult: merge with defaults and sync confidence
                    if matches!(ctor.type_name.node, TypeName::AgentResult) {
                        let merged = ConfidentValue::from_agent_result(fields);
                        let conf = combine_confidence(merged.confidence, min_conf);
                        return Ok(ConfidentValue::derived(merged.value, conf));
                    }
                    Ok(ConfidentValue::combined(Value::Record(fields), min_conf))
                }

                // ── CLI execution (issue #40) ────────────────────────────────
                Expr::Exec(command_expr) => {
                    let command = self.eval_expr(command_expr, env).await?;
                    let cmd_str = format!("{}", command.value);

                    if let Some(ref tracer) = self.tracer {
                        tracer.exec_call(&cmd_str);
                    }

                    let start = std::time::Instant::now();

                    // #639: a foreground command runs under the run owner, which
                    // kills it on timeout or cancellation and waits for the exit
                    // before the run can stop.
                    let mut cmd = tokio::process::Command::new("sh");
                    cmd.arg("-c").arg(&cmd_str);
                    if let Some(dir) = self.working_dir.as_ref() {
                        cmd.current_dir(dir.path());
                    }
                    let result = run_foreground(
                        cmd,
                        Some(std::time::Duration::from_secs(30)),
                        self.run_owner(),
                    )
                    .await;

                    let elapsed = start.elapsed();

                    match result {
                        Ok(output) => {
                            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                            let success = output.status.success();
                            let confidence = if success { 0.9 } else { 0.3 };
                            let text = if stdout.is_empty() { stderr } else { stdout };

                            if let Some(ref tracer) = self.tracer {
                                tracer.exec_return(&cmd_str, success, elapsed.as_millis() as u64);
                            }

                            Ok(ConfidentValue::from_exec(Value::Text(text), confidence))
                        }
                        Err(ForegroundError::Spawn(e)) | Err(ForegroundError::Wait(e)) => {
                            Err(RuntimeError::FlowError(format!("exec failed: {}", e)))
                        }
                        Err(ForegroundError::Timeout) => Err(RuntimeError::FlowError(format!(
                            "exec timed out after 30s: {}",
                            cmd_str
                        ))),
                        Err(ForegroundError::Stopped) => Err(RuntimeError::FlowError(
                            "exec refused: the run is stopping".into(),
                        )),
                    }
                }

                // ── command expression (issue #160, runtime in #161) ─────────
                Expr::Command(cmd_expr) => {
                    // 1. Evaluate the command argument
                    let cmd_val = self.eval_expr(&cmd_expr.cmd, env).await?;

                    // 2. Build process based on argv vs string mode
                    let (mut process, cmd_display) = match &cmd_val.value {
                        Value::Array(items) | Value::List(items) => {
                            let argv: Vec<String> =
                                items.iter().map(|item| format!("{}", item.value)).collect();
                            if argv.is_empty() {
                                return Err(RuntimeError::FlowError(
                                    "command requires at least one element in argv array"
                                        .to_string(),
                                ));
                            }
                            let mut cmd = tokio::process::Command::new(&argv[0]);
                            cmd.args(&argv[1..]);
                            let display = argv.join(" ");
                            (cmd, display)
                        }
                        Value::Text(s) => {
                            let mut cmd = tokio::process::Command::new("sh");
                            cmd.arg("-c").arg(s);
                            (cmd, s.clone())
                        }
                        other => {
                            return Err(RuntimeError::TypeError {
                                expected: "Text or Array".to_string(),
                                got: format!("{}", other),
                            });
                        }
                    };

                    // 3. Apply working directory (explicit `in` overrides agent-level sandbox dir)
                    if let Some(ref wd_expr) = cmd_expr.working_dir {
                        let wd = self.eval_expr(wd_expr, env).await?;
                        let dir = format!("{}", wd.value);
                        let dir = self.resolve_path(std::path::Path::new(&dir));
                        process.current_dir(dir);
                    } else if let Some(ref dir) = self.working_dir {
                        process.current_dir(dir.path());
                    }

                    // 4. Apply environment variables
                    if let Some(ref entries) = cmd_expr.env {
                        for entry in entries {
                            let val = self.eval_expr(&entry.node.value, env).await?;
                            process.env(&entry.node.key.node, format!("{}", val.value));
                        }
                    }

                    // 5. Determine timeout (default 30s)
                    let timeout_dur = cmd_expr
                        .timeout
                        .as_ref()
                        .map(|t| t.node.to_std())
                        .unwrap_or(std::time::Duration::from_secs(30));

                    // 6. Background mode — spawn and return handle (issue #162)
                    if matches!(cmd_expr.background, Some(ref s) if s.node) {
                        let mgr = self.command_manager.as_ref().ok_or_else(|| {
                            RuntimeError::Unsupported(
                                "background commands require a command manager".to_string(),
                            )
                        })?;

                        process.stdout(std::process::Stdio::piped());
                        process.stderr(std::process::Stdio::piped());
                        // #639: a background child dies with its handle, so a
                        // run that stops takes its commands down with it.
                        process.kill_on_drop(true);

                        let handle_id = mgr
                            .lock()
                            .unwrap()
                            .spawn_background(
                                process,
                                cmd_display.clone(),
                                Some(timeout_dur),
                                self.tracer.clone(),
                            )
                            .map_err(RuntimeError::FlowError)?;

                        if let Some(ref tracer) = self.tracer {
                            tracer.command_call(&cmd_display);
                            tracer.command_bg_spawn(&cmd_display, &handle_id);
                        }

                        return Ok(ConfidentValue::deterministic(Value::Text(handle_id)));
                    }

                    // 7. Trace and spawn (synchronous)
                    if let Some(ref tracer) = self.tracer {
                        tracer.command_call(&cmd_display);
                    }

                    let start = std::time::Instant::now();
                    // #639: a foreground command runs under the run owner, which
                    // refuses it once the run is stopping, kills it on timeout
                    // and waits for its exit before the run can finish.
                    let result = run_foreground(process, Some(timeout_dur), self.run_owner()).await;
                    let elapsed = start.elapsed();

                    // 8. Build structured result
                    match result {
                        Ok(output) => {
                            let stdout = String::from_utf8_lossy(&output.stdout)
                                .trim_end()
                                .to_string();
                            let stderr = String::from_utf8_lossy(&output.stderr)
                                .trim_end()
                                .to_string();
                            let success = output.status.success();
                            let exit_code = output.status.code().unwrap_or(-1) as f64;
                            let confidence = if success { 0.9 } else { 0.3 };

                            let mut fields = HashMap::new();
                            fields.insert(
                                "stdout".to_string(),
                                ConfidentValue::from_exec(Value::Text(stdout), confidence),
                            );
                            fields.insert(
                                "stderr".to_string(),
                                ConfidentValue::from_exec(Value::Text(stderr), confidence),
                            );
                            fields.insert(
                                "exit_code".to_string(),
                                ConfidentValue::from_exec(Value::Number(exit_code), confidence),
                            );
                            fields.insert(
                                "success".to_string(),
                                ConfidentValue::from_exec(Value::Bool(success), confidence),
                            );

                            if let Some(ref tracer) = self.tracer {
                                tracer.command_return(
                                    &cmd_display,
                                    success,
                                    elapsed.as_millis() as u64,
                                );
                            }

                            Ok(ConfidentValue::from_exec(Value::Record(fields), confidence))
                        }
                        Err(ForegroundError::Spawn(e)) | Err(ForegroundError::Wait(e)) => Err(
                            RuntimeError::FlowError(format!("command failed to spawn: {}", e)),
                        ),
                        Err(ForegroundError::Timeout) => Err(RuntimeError::FlowError(format!(
                            "command timed out after {:?}: {}",
                            timeout_dur, cmd_display
                        ))),
                        Err(ForegroundError::Stopped) => Err(RuntimeError::FlowError(
                            "command refused: the run is stopping".into(),
                        )),
                    }
                }

                Expr::Session(session) => self.eval_session_expr(session, env).await,

                // ── command.method() expressions (issue #162) ────────────────
                Expr::CommandMethod(method, args) => {
                    if builtins::namespace_call("command", &method.node, false)
                        == Some(builtins::NamespaceCall::Unknown)
                    {
                        return Err(RuntimeError::UnknownFunction {
                            name: format!("command.{}", method.node),
                        });
                    }
                    let mut arg_vals = Vec::new();
                    for arg in args {
                        arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                    }
                    let mgr = self.command_manager.as_ref().ok_or_else(|| {
                        RuntimeError::Unsupported(
                            "command.* requires a command manager".to_string(),
                        )
                    })?;
                    let handle = arg_vals
                        .first()
                        .map(|v| format!("{}", v.value))
                        .unwrap_or_default();
                    match method.node.as_str() {
                        "status" => mgr
                            .lock()
                            .unwrap()
                            .status(&handle)
                            .map_err(RuntimeError::FlowError),
                        "output" => mgr
                            .lock()
                            .unwrap()
                            .output(&handle)
                            .map_err(RuntimeError::FlowError),
                        "cancel" => {
                            mgr.lock()
                                .unwrap()
                                .cancel(&handle)
                                .map_err(RuntimeError::FlowError)?;
                            Ok(ConfidentValue::deterministic(Value::Unit))
                        }
                        other => Err(RuntimeError::UnknownFunction {
                            name: format!("command.{}", other),
                        }),
                    }
                }

                // ── session.method() expressions (issue #192) ────────────────
                Expr::SessionMethod(method, args) => {
                    if builtins::namespace_call("session", &method.node, false)
                        == Some(builtins::NamespaceCall::Unknown)
                    {
                        return Err(RuntimeError::UnknownFunction {
                            name: format!("session.{}", method.node),
                        });
                    }
                    let mut arg_vals = Vec::new();
                    for arg in args {
                        arg_vals.push(self.eval_expr(&arg.node.value, env).await?);
                    }
                    let manager = self.session_manager_or_default();
                    let id = arg_vals
                        .first()
                        .map(|v| format!("{}", v.value))
                        .unwrap_or_default();
                    match method.node.as_str() {
                        "status" => match manager.session_state(&id) {
                            Some(state) => {
                                let text = |s: &str| {
                                    ConfidentValue::deterministic(Value::Text(s.to_string()))
                                };
                                let num = |n: f64| ConfidentValue::deterministic(Value::Number(n));
                                let mut fields = std::collections::HashMap::new();
                                fields.insert("status".to_string(), text(state.status.as_str()));
                                fields.insert("cost_usd".to_string(), num(state.cost_usd as f64));
                                fields.insert(
                                    "started_at".to_string(),
                                    text(&state.started_at.to_rfc3339()),
                                );
                                fields.insert(
                                    "updated_at".to_string(),
                                    text(&state.updated_at.to_rfc3339()),
                                );
                                if let Some(err) = &state.error {
                                    fields.insert("error".to_string(), text(err));
                                }
                                Ok(ConfidentValue::deterministic(Value::Record(fields)))
                            }
                            None => Ok(ConfidentValue::deterministic(Value::Text(format!(
                                "unknown session: {}",
                                id
                            )))),
                        },
                        other => Err(RuntimeError::UnknownFunction {
                            name: format!("session.{}", other),
                        }),
                    }
                }

                // ── LLM expressions ───────────────────────────────────────────
                Expr::Reason(reason) => {
                    let prompt = self.eval_expr(&reason.prompt, env).await?;
                    let mut prompt_text = format!("{}", prompt.value);
                    if self.take_nudge() {
                        prompt_text =
                            format!("{}\n{}", crate::runtime::agent::NUDGE_LINE, prompt_text);
                    }
                    let phase = reason.phase.as_ref().map(|s| s.node.clone());
                    let request_id = Tracer::new_request_id();

                    if let Some(ref tracer) = self.tracer {
                        tracer.llm_request(&request_id, "reason", &prompt_text);
                    }

                    let request = CompletionRequest::simple(&prompt_text);
                    let hint = crate::llm::CapabilityHint {
                        // When a phase is declared, it overrides the historical
                        // QualityTier hint — the runtime consults [llm.routing]
                        // to pick a provider chain. Bare `reason` calls keep
                        // the legacy Balanced tier so existing programs are
                        // unaffected.
                        quality: if phase.is_some() {
                            None
                        } else {
                            Some(crate::llm::QualityTier::Balanced)
                        },
                        phase: phase.clone(),
                        ..Default::default()
                    };
                    let response = self
                        .providers
                        .resolve_and_complete_admitted(
                            request,
                            Some(&hint),
                            self.llm_admission(Some(&hint)),
                        )
                        .await
                        .map_err(Self::provider_error_to_runtime)?;
                    let confidence = response.confidence.clone();
                    if let Some(ref tracer) = self.tracer {
                        tracer.llm_response(&LLMResponseInfo {
                            request_id: &request_id,
                            operation: "reason",
                            provider: &response.provider_name,
                            model: &response.model_used,
                            tokens_in: response.tokens_in,
                            tokens_out: response.tokens_out,
                            cost_usd: response.cost_usd,
                            confidence: confidence.clone(),
                            agent_name: self.agent_name.as_deref(),
                            phase: phase.as_deref(),
                        });
                    }
                    let usage = self.track_usage(
                        response.tokens_in,
                        response.tokens_out,
                        response.cost_usd,
                    );
                    usage?;

                    let value = Value::Text(response.content);
                    Ok(match confidence.value {
                        Some(c) => ConfidentValue::from_llm(value, c),
                        None => ConfidentValue::unknown(value),
                    })
                }

                Expr::Classify(classify) => {
                    let input = self.eval_expr(&classify.input, env).await?;
                    let labels: Vec<String> =
                        classify.labels.iter().map(|l| l.node.clone()).collect();
                    let prompt = format!(
                    "Classify the following into exactly one of these categories: {}\n\nInput: {}\n\nRespond with just the category name.",
                    labels.join(", "),
                    input.value,
                );
                    let phase = classify.phase.as_ref().map(|s| s.node.clone());
                    let request_id = Tracer::new_request_id();

                    if let Some(ref tracer) = self.tracer {
                        tracer.llm_request(&request_id, "classify", &prompt);
                    }

                    let request = CompletionRequest::simple(&prompt).with_temperature(0.0);
                    let hint = crate::llm::CapabilityHint {
                        quality: if phase.is_some() {
                            None
                        } else {
                            Some(crate::llm::QualityTier::Fast)
                        },
                        phase: phase.clone(),
                        ..Default::default()
                    };
                    let response = self
                        .providers
                        .resolve_and_complete_admitted(
                            request,
                            Some(&hint),
                            self.llm_admission(Some(&hint)),
                        )
                        .await
                        .map_err(Self::provider_error_to_runtime)?;
                    let trimmed = response.content.trim().to_string();
                    let mut confidence = response.confidence.clone();
                    // #814 contract 4: an off-list label is known wrong (0.0)
                    // before the trace event. Old recordings keep their branch.
                    if !confidence.is_old_estimate()
                        && !labels.iter().any(|label| label == &trimmed)
                    {
                        // 0.0 by the label rule, with its own origin, whatever
                        // the provider's confidence was.
                        confidence = AnswerConfidence {
                            value: Some(0.0),
                            origin: crate::llm::ConfidenceOrigin::Label,
                        };
                    }
                    if let Some(ref tracer) = self.tracer {
                        tracer.llm_response(&LLMResponseInfo {
                            request_id: &request_id,
                            operation: "classify",
                            provider: &response.provider_name,
                            model: &response.model_used,
                            tokens_in: response.tokens_in,
                            tokens_out: response.tokens_out,
                            cost_usd: response.cost_usd,
                            confidence: confidence.clone(),
                            agent_name: self.agent_name.as_deref(),
                            phase: phase.as_deref(),
                        });
                    }
                    let usage = self.track_usage(
                        response.tokens_in,
                        response.tokens_out,
                        response.cost_usd,
                    );
                    usage?;

                    let value = Value::Text(trimmed);
                    Ok(match confidence.value {
                        Some(c) => ConfidentValue::from_llm(value, c),
                        None => ConfidentValue::unknown(value),
                    })
                }

                Expr::Search(query_expr) => {
                    let query_val = self.eval_expr(query_expr, env).await?;
                    let query_text = format!("{}", query_val.value);
                    let web_config = self.config.as_ref().and_then(|c| c.web.as_ref());
                    let client = crate::runtime::http_client::ForgeHttpClient::new(web_config);
                    match crate::runtime::http_client::search(&client, &query_text, web_config)
                        .await
                    {
                        Ok(results) => {
                            let items: Vec<ConfidentValue> = results
                                .into_iter()
                                .map(|r| {
                                    let mut fields = HashMap::new();
                                    fields.insert(
                                        "title".into(),
                                        ConfidentValue::deterministic(Value::Text(r.title)),
                                    );
                                    fields.insert(
                                        "url".into(),
                                        ConfidentValue::deterministic(Value::Text(r.url)),
                                    );
                                    fields.insert(
                                        "snippet".into(),
                                        ConfidentValue::deterministic(Value::Text(r.snippet)),
                                    );
                                    ConfidentValue::deterministic(Value::Record(fields))
                                })
                                .collect();
                            Ok(ConfidentValue::deterministic(Value::List(items)))
                        }
                        Err(e) => Err(RuntimeError::FlowError(e)),
                    }
                }

                Expr::Recall(query_expr) => {
                    let query_val = self.eval_expr(query_expr, env).await?;
                    let query_text = format!("{}", query_val.value);
                    self.knowledge_recall(&query_text, DEFAULT_RECALL_TOKEN_BUDGET)
                }

                // ── Find (instance discovery, issue #84) ─────────────────────
                Expr::Find(find) => {
                    let ir = self.instance_registry.as_ref().ok_or_else(|| {
                        RuntimeError::Unsupported("find requires instance registry".into())
                    })?;
                    // No registry guard is held across an `.await` (#623
                    // follow-up): the alias expression can call a provider, and
                    // a `fn main` run stops polling the body every 50 ms to
                    // drain detached results under the write lock, so a body
                    // parked here on an await while holding the read guard
                    // would never be polled again.
                    match &find.kind {
                        FindKind::ByAlias(alias_expr) => {
                            let alias_val = self.eval_expr(alias_expr, env).await?;
                            let alias_str = format!("{}", alias_val.value);
                            let registry = ir.read().await;
                            match registry.find_by_alias(&alias_str) {
                                Some(info) => Ok(instance_info_to_record(&info)),
                                None => Err(RuntimeError::FlowError(format!(
                                    "no agent instance found with alias \"{}\"",
                                    alias_str
                                ))),
                            }
                        }
                        FindKind::AllByTemplate(template) => {
                            let registry = ir.read().await;
                            let instances = registry.find_by_name(&template.node);
                            let records: Vec<ConfidentValue> =
                                instances.iter().map(instance_info_to_record).collect();
                            Ok(ConfidentValue::deterministic(Value::Array(records)))
                        }
                        FindKind::AllByTemplateFiltered(template, state) => {
                            let registry = ir.read().await;
                            let instances = registry.find_by_name(&template.node);
                            let records: Vec<ConfidentValue> = instances
                                .iter()
                                .filter(|info| {
                                    info.lifecycle_state.as_deref() == Some(state.node.as_str())
                                })
                                .map(instance_info_to_record)
                                .collect();
                            Ok(ConfidentValue::deterministic(Value::Array(records)))
                        }
                    }
                }

                // ── Composition ───────────────────────────────────────────────
                Expr::TryOr(primary, fallback) => match self.eval_expr(primary, env).await {
                    Ok(val) => Ok(val),
                    Err(e) => match self.uncatchable_error(&e) {
                        Some(error) => Err(error),
                        None => self.eval_expr(fallback, env).await,
                    },
                },

                Expr::Compose(parts) => {
                    if parts.is_empty() {
                        return Ok(ConfidentValue::deterministic(Value::Unit));
                    }
                    let mut current = self.eval_expr(&parts[0], env).await?;
                    for part in &parts[1..] {
                        env.push_scope();
                        env.bind("_pipe", current);
                        current = self.eval_expr(part, env).await?;
                        env.pop_scope();
                    }
                    Ok(current)
                }

                Expr::FanOut(parts) => {
                    let mut results = Vec::new();
                    for part in parts {
                        results.push(self.eval_expr(part, env).await?);
                    }
                    let min_conf = results
                        .iter()
                        .map(|r| r.confidence)
                        .fold(Some(1.0_f32), combine_confidence);
                    Ok(ConfidentValue::derived(Value::Array(results), min_conf))
                }
            }
        }
    }
    // ── Task/Pure call helpers ─────────────────────────────────────────────────

    /// Apply the language's call binding rules to already evaluated arguments,
    /// returning values ordered by parameter. Type constructors, pools and
    /// built-ins do not go through these rules.
    fn bind_call_values(
        callee: &str,
        params: &[Spanned<Param>],
        call_args: &[Spanned<CallArg>],
        args: Vec<ConfidentValue>,
        call_span: Span,
    ) -> Result<Vec<ConfidentValue>, RuntimeError> {
        let order = bind_call_args(callee, params, call_args, call_span).map_err(|errors| {
            RuntimeError::CallArgumentError(
                errors
                    .into_iter()
                    .next()
                    .map(|error| error.message)
                    .unwrap_or_else(|| format!("call to `{callee}`: invalid arguments")),
            )
        })?;
        let mut slots: Vec<Option<ConfidentValue>> = args.into_iter().map(Some).collect();
        Ok(order
            .into_iter()
            .map(|index| slots[index].take().expect("bound argument present"))
            .collect())
    }

    fn bind_task_params(env: &mut Env, decl: &TaskDecl, args: &[ConfidentValue]) {
        for (i, param) in decl.needs.iter().enumerate() {
            let val = args
                .get(i)
                .cloned()
                .unwrap_or(ConfidentValue::deterministic(Value::Unit));
            env.bind(&param.node.name, val);
        }
    }

    pub(crate) async fn call_task(
        &self,
        decl: &TaskDecl,
        args: Vec<ConfidentValue>,
    ) -> Result<ConfidentValue, RuntimeError> {
        self.call_task_at(decl, args, decl.name.span).await
    }

    async fn call_task_at(
        &self,
        decl: &TaskDecl,
        args: Vec<ConfidentValue>,
        call_site: Span,
    ) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ref tracer) = self.tracer {
            tracer.task_call(&decl.name.node);
        }

        // The body's call frame ends before `if fails` runs, so the block
        // sees the same state as a `try task() or ...` fallback.
        let body_result = {
            let _depth = match self.enter_call(&decl.name.node, call_site) {
                Ok(depth) => depth,
                Err(error) => return self.finish_task_call(&decl.name.node, Err(error), None),
            };
            tokio::task::consume_budget().await;
            let mut env = Env::new();
            Self::bind_task_params(&mut env, decl, &args);
            match &decl.body.node {
                TaskBody::Do(stmts) => match self.exec_stmts(stmts, &mut env).await {
                    Ok(val) => Ok(val),
                    Err(RuntimeError::GiveSignal(val, ..)) => Ok(val),
                    Err(e) => Err(e),
                },
                TaskBody::Is(expr) => self.eval_expr(expr, &mut env).await,
            }
        };

        let failure = match body_result {
            Ok(val) => return self.finish_task_call(&decl.name.node, Ok(val), None),
            Err(error) => {
                if let Some(error) = self.uncatchable_error(&error) {
                    return self.finish_task_call(&decl.name.node, Err(error), None);
                }
                error
            }
        };

        let Some(if_fails) = &decl.if_fails else {
            return self.finish_task_call(&decl.name.node, Err(failure), None);
        };

        let error_kind = Self::trace_error_kind(&failure);
        let mut fail_env = Env::new();
        Self::bind_task_params(&mut fail_env, decl, &args);
        let result = match self.exec_stmts(if_fails, &mut fail_env).await {
            Ok(val) => Ok(val),
            Err(RuntimeError::GiveSignal(val, ..)) => Ok(val),
            Err(error) => Err(error),
        };
        let handled = result.is_ok().then_some(error_kind);
        self.finish_task_call(&decl.name.node, result, handled)
    }

    fn finish_task_call(
        &self,
        name: &str,
        result: Result<ConfidentValue, RuntimeError>,
        handled: Option<&str>,
    ) -> Result<ConfidentValue, RuntimeError> {
        if let Some(ref tracer) = self.tracer {
            match handled {
                Some(kind) => tracer.task_return_handled(name, kind),
                None => tracer.task_return(name, result.is_ok()),
            }
        }
        result
    }

    async fn call_pure_at(
        &self,
        decl: &PureDecl,
        args: Vec<ConfidentValue>,
        call_site: Span,
    ) -> Result<ConfidentValue, RuntimeError> {
        let _depth = self.enter_call(&decl.name.node, call_site)?;
        tokio::task::consume_budget().await;
        let mut env = Env::new();
        for (i, param) in decl.needs.iter().enumerate() {
            let val = args
                .get(i)
                .cloned()
                .unwrap_or(ConfidentValue::deterministic(Value::Unit));
            env.bind(&param.node.name, val);
        }
        let result = match self.exec_stmts(&decl.body, &mut env).await {
            Ok(val) => val,
            Err(RuntimeError::GiveSignal(val, ..)) => val,
            Err(e) => return Err(e),
        };
        // A pure computation is no surer than its arguments (#827).
        Ok(result.capped(min_confidence(&args)))
    }

    // ── Flow execution ────────────────────────────────────────────────────────

    #[cfg(test)]
    async fn call_flow(
        &self,
        decl: &FlowDecl,
        args: Vec<ConfidentValue>,
    ) -> Result<ConfidentValue, RuntimeError> {
        self.call_flow_at(decl, args, decl.name.span).await
    }

    async fn call_flow_at(
        &self,
        decl: &FlowDecl,
        args: Vec<ConfidentValue>,
        call_site: Span,
    ) -> Result<ConfidentValue, RuntimeError> {
        let _depth = self.enter_call(&decl.name.node, call_site)?;
        tokio::task::consume_budget().await;
        use crate::planner::FlowPlanner;

        let graph = FlowPlanner::dependency_graph(decl)
            .map_err(|e| RuntimeError::FlowError(e.to_string()))?;
        let waves = FlowPlanner::execution_waves(&graph)
            .map_err(|e| RuntimeError::FlowError(e.to_string()))?;

        // Build stage lookup
        let stage_map: HashMap<String, StageDecl> = decl
            .stages
            .iter()
            .map(|s| (s.node.name.node.clone(), s.node.clone()))
            .collect();

        // Bind flow parameters
        let mut flow_args: HashMap<String, ConfidentValue> = HashMap::new();
        for (i, param) in decl.needs.iter().enumerate() {
            let val = args
                .get(i)
                .cloned()
                .unwrap_or(ConfidentValue::deterministic(Value::Unit));
            flow_args.insert(param.node.name.clone(), val);
        }

        let mut stage_outputs: HashMap<String, HashMap<String, ConfidentValue>> = HashMap::new();
        let mut last_result = ConfidentValue::deterministic(Value::Unit);

        if let Some(ref tracer) = self.tracer {
            tracer.flow_start(&decl.name.node, waves.len());
        }

        for (wave_idx, wave) in waves.iter().enumerate() {
            if let Some(ref tracer) = self.tracer {
                tracer.wave_start(wave_idx, wave);
            }

            // #639 decision 15: work that arrives after the stop is refused
            // before the wave starts anything — a one-stage wave included.
            if self.run_owner().is_some_and(|owner| owner.is_stopped()) {
                return Err(RuntimeError::FlowError(
                    "flow refused: the run is stopping".into(),
                ));
            }

            if wave.len() == 1 {
                // Single stage — no spawn overhead
                let stage_name = &wave[0];
                let stage_decl = &stage_map[stage_name];
                let (bindings, give_val) = self
                    .execute_stage(stage_name, stage_decl, &flow_args, &stage_outputs)
                    .await?;
                if let Some(gv) = give_val {
                    last_result = gv;
                }
                stage_outputs.insert(stage_name.clone(), bindings);
            } else {
                // Multiple stages — run concurrently under the run owner (#639),
                // so a stop aborts the whole wave and a refused stage leaves no
                // sibling running behind it.
                type StageBindings = (HashMap<String, ConfidentValue>, Option<ConfidentValue>);
                type StageResult = (usize, Result<StageBindings, RuntimeError>);
                let mut set: tokio::task::JoinSet<StageResult> = tokio::task::JoinSet::new();
                let gate = PublishGate::new();
                let _close_gate = PublishGateGuard(gate.clone());
                let mut stage_gates = ACTIVE_PUBLISH_GATES
                    .try_with(|gates| gates.clone())
                    .unwrap_or_default();
                stage_gates.push(gate.clone());
                // A stage's declared index travels in its result, and a panic
                // ends the task before it can return one: the id of the task
                // each stage was spawned as is recorded here at spawn time, so
                // a join error is still attributed to the stage it belongs to.
                let mut stage_ids: HashMap<tokio::task::Id, usize> = HashMap::new();
                for (index, stage_name) in wave.iter().enumerate() {
                    let stage_decl = stage_map[stage_name].clone();
                    let flow_args_clone = flow_args.clone();
                    let stage_outputs_clone = stage_outputs.clone();
                    let executor_clone = self.clone();
                    let stage_gates = stage_gates.clone();
                    let name = stage_name.clone();

                    let stage = async move {
                        ACTIVE_PUBLISH_GATES
                            .scope(stage_gates, async move {
                                let result = executor_clone
                                    .execute_stage(
                                        &name,
                                        &stage_decl,
                                        &flow_args_clone,
                                        &stage_outputs_clone,
                                    )
                                    .await;
                                (index, result)
                            })
                            .await
                    };
                    let task_id = match self.run_owner() {
                        Some(owner) => owner.try_spawn_in_set(&mut set, stage),
                        None => {
                            let abort = set.spawn(stage);
                            Some(abort.id())
                        }
                    };
                    let Some(task_id) = task_id else {
                        // The wave never started: refuse it. A sibling parked in
                        // a synchronous call cannot be aborted, so the drain is
                        // bounded and the owner counts what is left.
                        Self::abort_and_drain(&mut set).await;
                        return Err(RuntimeError::FlowError(
                            "flow refused: the run is stopping".into(),
                        ));
                    };
                    stage_ids.insert(task_id, index);
                }

                // A failing or panicking stage takes its siblings down with it.
                // The drain that follows is bounded (#639): a stage inside a
                // synchronous call does not end, and the flow must not wait for
                // it. It keeps collecting while it drains, so the error that
                // surfaces is the terminal one when there is one, else the
                // one of the lowest declared failing stage, whatever the
                // completion order was, and the cancellations the abort
                // caused are not failures. Results are applied in the
                // wave's declared order, not in completion order.
                let mut results: Vec<(usize, StageBindings)> = Vec::with_capacity(wave.len());
                let mut stage_joined: Vec<bool> = vec![false; wave.len()];
                let mut failure: Option<(usize, RuntimeError)> = None;
                let mut drain_deadline: Option<tokio::time::Instant> = None;
                // The join below races the owner's stop signal, so a stop
                // landing while no join is ready arms the deadline instead
                // of leaving the wave waiting without a bound for a sibling
                // in a synchronous call. `None` means a stop fired; the
                // deadline is armed at the one place that sees it.
                let mut stop_rx = self.run_owner().map(|owner| owner.stop_receiver());
                while !set.is_empty() {
                    if drain_deadline.is_none() && stop_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                        drain_deadline = Some(tokio::time::Instant::now() + DETACHED_STOP_LIMIT);
                    }
                    let next = async {
                        match &mut stop_rx {
                            Some(rx) => tokio::select! {
                                biased;
                                joined = set.join_next_with_id() => Some(joined),
                                _ = rx.changed() => None,
                            },
                            None => Some(set.join_next_with_id().await),
                        }
                    };
                    let joined = match drain_deadline {
                        Some(deadline) => match tokio::time::timeout_at(deadline, next).await {
                            Ok(Some(joined)) => joined,
                            // A stop fired while the deadline already ran:
                            // re-enter with the same deadline.
                            Ok(None) => continue,
                            // A stage is still in a synchronous call.
                            Err(_) => break,
                        },
                        None => match next.await {
                            Some(joined) => joined,
                            None => {
                                drain_deadline =
                                    Some(tokio::time::Instant::now() + DETACHED_STOP_LIMIT);
                                continue;
                            }
                        },
                    };
                    let mut failed = false;
                    match joined {
                        Some(Ok((_, (index, Ok(bindings))))) => {
                            if let Some(done) = stage_joined.get_mut(index) {
                                *done = true;
                            }
                            results.push((index, bindings));
                        }
                        Some(Ok((_, (index, Err(e))))) => {
                            if let Some(done) = stage_joined.get_mut(index) {
                                *done = true;
                            }
                            if Self::failure_wins(failure.as_ref(), index, &e) {
                                failure = Some((index, e));
                            }
                            failed = true;
                        }
                        Some(Err(e)) if e.is_cancelled() => {
                            // The abort this wave asked for; not a failure.
                            if let Some(&index) = stage_ids.get(&e.id()) {
                                if let Some(done) = stage_joined.get_mut(index) {
                                    *done = true;
                                }
                            }
                        }
                        Some(Err(e)) => {
                            let index = stage_ids.get(&e.id()).copied().unwrap_or(usize::MAX);
                            if let Some(done) = stage_joined.get_mut(index) {
                                *done = true;
                            }
                            let join_error =
                                RuntimeError::FlowError(format!("stage join error: {}", e));
                            if Self::failure_wins(failure.as_ref(), index, &join_error) {
                                failure = Some((index, join_error));
                            }
                            failed = true;
                        }
                        None => break,
                    }
                    if failed {
                        set.abort_all();
                    }
                    // A terminal stage error ends the flow without the wave's
                    // own drain deadline, so the run's own stop is the single
                    // bounded wait instead of a second stop deadline for a
                    // synchronously held sibling (#650). The wave never seals
                    // the owner (#655): a seal aborts the task that hosts the
                    // flow, the typed error is dropped with it, and the run can
                    // return Ok. The eager path is only taken once every
                    // lower-declared stage has been joined, so the
                    // declared-order rule still holds when an earlier stage can
                    // still fail; that is why the check runs after every join,
                    // not only after a failing one: a sibling cancelled by the
                    // abort is what completes the lower-declared set.
                    if failure.as_ref().is_some_and(|(index, error)| {
                        detached_terminal(error)
                            && stage_joined
                                .get(..*index)
                                .is_some_and(|lower| lower.iter().all(|&done| done))
                    }) {
                        let (_, error) = failure.expect("failure recorded");
                        // With an owner, the run's own stop is the single
                        // bounded wait for the aborted stages. Without one
                        // (an endpoint under `forge serve` / `forge send`)
                        // nothing else waits for them, so drain here, with
                        // the same bound, before returning (#665).
                        if self.run_owner().is_none() {
                            Self::abort_and_drain(&mut set).await;
                        }
                        return Err(error);
                    }
                    if failed {
                        drain_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + DETACHED_STOP_LIMIT
                        });
                    }
                }

                // What did not end is dropped with the set, which aborts it. A
                // stage inside a synchronous call is abortable but not joinable,
                // so the flow returns the lowest declared failure instead of
                // waiting for it; with an owner that stage is one of its tasks
                // and the stop counts it as outstanding.
                drop(set);

                if let Some((_, error)) = failure {
                    return Err(error);
                }
                // A wave whose stages were all cancelled by a stop must not
                // look like an empty success (#650).
                if results.len() < wave.len()
                    && self.run_owner().is_some_and(|owner| owner.is_stopped())
                {
                    return Err(RuntimeError::FlowError(
                        "flow refused: the run is stopping".into(),
                    ));
                }
                results.sort_by_key(|(index, _)| *index);
                for (index, (bindings, give_val)) in results {
                    if let Some(gv) = give_val {
                        last_result = gv;
                    }
                    stage_outputs.insert(wave[index].clone(), bindings);
                }
            }

            if let Some(ref tracer) = self.tracer {
                tracer.wave_complete(wave_idx);
            }
        }

        if let Some(ref tracer) = self.tracer {
            tracer.flow_complete(&decl.name.node);
        }

        Ok(last_result)
    }

    /// Whether a newly joined stage error replaces the recorded failure. A
    /// terminal error (`detached_terminal`, as in the eager return) wins over
    /// everything, control flow and stop refusals win over ordinary errors,
    /// and within one class the lowest declared stage wins.
    fn failure_wins(
        current: Option<&(usize, RuntimeError)>,
        index: usize,
        error: &RuntimeError,
    ) -> bool {
        match current {
            None => true,
            Some((first, first_error)) => {
                let rank = |error: &RuntimeError| {
                    if detached_terminal(error) {
                        2
                    } else {
                        i32::from(Self::is_uncatchable_runtime_error(error))
                    }
                };
                match rank(error).cmp(&rank(first_error)) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => index < *first,
                }
            }
        }
    }

    /// Abort a wave's remaining stages and wait for the ones that can still
    /// end, inside one deadline (#639): a task inside a synchronous call does
    /// not end when it is aborted, and the flow must not wait for it. Whatever
    /// is left stays tracked by the run owner and is counted at the stop.
    async fn abort_and_drain<T: Send + 'static>(set: &mut tokio::task::JoinSet<T>) {
        set.abort_all();
        let deadline = tokio::time::Instant::now() + DETACHED_STOP_LIMIT;
        while !set.is_empty() {
            if tokio::time::timeout_at(deadline, set.join_next())
                .await
                .is_err()
            {
                break;
            }
        }
    }

    async fn execute_stage(
        &self,
        stage_name: &str,
        stage_decl: &StageDecl,
        flow_args: &HashMap<String, ConfidentValue>,
        stage_outputs: &HashMap<String, HashMap<String, ConfidentValue>>,
    ) -> Result<(HashMap<String, ConfidentValue>, Option<ConfidentValue>), RuntimeError> {
        if let Some(ref tracer) = self.tracer {
            tracer.stage_start(stage_name);
        }

        let mut env = Env::new();

        // Bind flow arguments
        for (name, val) in flow_args {
            env.bind(name, val.clone());
        }

        // Bind stage dependencies as Records
        let mut needed_stages: HashMap<String, Option<Vec<String>>> = HashMap::new();
        for needs_ref in &stage_decl.needs {
            let stage = &needs_ref.node.stage;
            match &needs_ref.node.field {
                NeedsRefField::Glob => {
                    needed_stages.insert(stage.clone(), None);
                }
                NeedsRefField::Named(field) => {
                    needed_stages
                        .entry(stage.clone())
                        .and_modify(|v| {
                            if let Some(fields) = v {
                                fields.push(field.clone());
                            }
                        })
                        .or_insert(Some(vec![field.clone()]));
                }
            }
        }

        for (dep_stage, fields_opt) in &needed_stages {
            let dep_bindings = stage_outputs.get(dep_stage).ok_or_else(|| {
                RuntimeError::FlowError(format!(
                    "stage '{}' output not available for stage '{}'",
                    dep_stage, stage_name
                ))
            })?;

            let record: HashMap<String, ConfidentValue> = match fields_opt {
                None => dep_bindings.clone(),
                Some(fields) => fields
                    .iter()
                    .filter_map(|f| dep_bindings.get(f).map(|v| (f.clone(), v.clone())))
                    .collect(),
            };

            let confidence = min_confidence(record.values());
            env.bind(
                dep_stage,
                ConfidentValue::combined(Value::Record(record), confidence),
            );
        }

        // Push scope so we can extract stage-produced bindings
        env.push_scope();

        // exec_stmts propagates GiveSignal as Err — catch it here at the
        // stage boundary so give values are captured correctly.
        let result = match self.exec_stmts(&stage_decl.body, &mut env).await {
            Ok(val) => val,
            Err(RuntimeError::GiveSignal(val, ..)) => val,
            Err(e) => return Err(e),
        };
        let give_value = match &result.value {
            Value::Unit => None,
            _ => Some(result),
        };

        let stage_bindings = env.top_scope_bindings();

        if let Some(ref tracer) = self.tracer {
            tracer.stage_complete(stage_name, give_value.is_some());
        }

        Ok((stage_bindings, give_value))
    }
}

// ── Helper functions ──────────────────────────────────────────────────────────

fn runtime_expr_label(expr: &Spanned<Expr>) -> Option<String> {
    match &expr.node {
        Expr::Ident(name) => Some(name.clone()),
        Expr::Paren(inner) => runtime_expr_label(inner).map(|inner| format!("({inner})")),
        Expr::FieldAccess(base, field) => {
            Some(format!("{}.{}", runtime_expr_label(base)?, field.node))
        }
        _ => None,
    }
}

fn runtime_method_call_label(obj: &Spanned<Expr>, method: &str) -> String {
    match runtime_expr_label(obj) {
        Some(receiver) => format!("{receiver}.{method}()"),
        None => format!(".{method}()"),
    }
}

/// Convert an `InstanceInfo` into a deterministic `Value::Record` for the `find` expression.
fn instance_info_to_record(info: &InstanceInfo) -> ConfidentValue {
    let mut fields = HashMap::new();
    fields.insert(
        "id".to_string(),
        ConfidentValue::deterministic(Value::Text(info.instance_id.to_string())),
    );
    fields.insert(
        "name".to_string(),
        ConfidentValue::deterministic(Value::Text(info.agent_name.clone())),
    );
    fields.insert(
        "alias".to_string(),
        match &info.alias {
            Some(a) => ConfidentValue::deterministic(Value::Text(a.clone())),
            None => ConfidentValue::deterministic(Value::Unit),
        },
    );
    fields.insert(
        "status".to_string(),
        ConfidentValue::deterministic(Value::Text(match info.status {
            InstanceStatus::Running => "running".to_string(),
            InstanceStatus::Stopping => "stopping".to_string(),
            InstanceStatus::Ended => "ended".to_string(),
        })),
    );
    fields.insert(
        "lifecycle".to_string(),
        match &info.lifecycle_state {
            Some(s) => ConfidentValue::deterministic(Value::Text(s.clone())),
            None => ConfidentValue::deterministic(Value::Unit),
        },
    );
    ConfidentValue::deterministic(Value::Record(fields))
}

fn executor_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Text(_) => "Text",
        Value::Number(_) => "Number",
        Value::Bool(_) => "Bool",
        Value::Unit => "Unit",
        Value::List(_) => "List",
        Value::Record(_) => "Record",
        Value::Array(_) => "Array",
    }
}

fn knowledge_text_arg(
    values: &mut HashMap<&str, ConfidentValue>,
    spec: &KnowledgeCallSpec,
    name: &str,
) -> Result<(String, Option<f32>), RuntimeError> {
    let ConfidentValue {
        value, confidence, ..
    } = values
        .remove(name)
        .expect("validated argument was evaluated");
    match value {
        Value::Text(s) => Ok((s, confidence)),
        other => Err(RuntimeError::FlowError(format!(
            "{}: argument `{name}` must be Text, got {}",
            spec.name,
            executor_value_kind(&other)
        ))),
    }
}

fn knowledge_whole_number_arg(
    values: &mut HashMap<&str, ConfidentValue>,
    spec: &KnowledgeCallSpec,
    name: &str,
) -> Result<usize, RuntimeError> {
    match values
        .remove(name)
        .expect("validated argument was evaluated")
        .value
    {
        Value::Number(n) if n.is_finite() && n >= 0.0 && n.fract() == 0.0 => Ok(n as usize),
        Value::Number(n) => Err(RuntimeError::FlowError(format!(
            "{}: argument `{name}` must be a non-negative integer, got {n}",
            spec.name
        ))),
        other => Err(RuntimeError::FlowError(format!(
            "{}: argument `{name}` must be a Number, got {}",
            spec.name,
            executor_value_kind(&other)
        ))),
    }
}

fn truthy(cv: &ConfidentValue) -> bool {
    truthy_val(&cv.value)
}

fn truthy_val(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::Text(s) => !s.is_empty(),
        Value::Number(n) => *n != 0.0,
        Value::Unit => false,
        Value::List(v) | Value::Array(v) => !v.is_empty(),
        Value::Record(m) => !m.is_empty(),
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Text(a), Value::Text(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => (a - b).abs() < f64::EPSILON,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Unit, Value::Unit) => true,
        _ => false,
    }
}

/// Render a built-in argument as text without allocating when it is already Text.
fn builtin_text_arg<'a>(args: &'a [ConfidentValue], i: usize) -> std::borrow::Cow<'a, str> {
    match args.get(i).map(|value| &value.value) {
        Some(Value::Text(text)) => std::borrow::Cow::Borrowed(text),
        Some(other) => std::borrow::Cow::Owned(other.to_string()),
        None => std::borrow::Cow::Borrowed(""),
    }
}

fn eval_binop(left: &Value, op: &BinOp, right: &Value) -> Result<Value, RuntimeError> {
    match (left, op, right) {
        // Arithmetic
        (Value::Number(a), BinOp::Add, Value::Number(b)) => Ok(Value::Number(a + b)),
        (Value::Number(a), BinOp::Sub, Value::Number(b)) => Ok(Value::Number(a - b)),
        (Value::Number(a), BinOp::Mul, Value::Number(b)) => Ok(Value::Number(a * b)),
        (Value::Number(a), BinOp::Div, Value::Number(b)) => {
            if *b == 0.0 {
                return Err(RuntimeError::DivisionByZero);
            }
            Ok(Value::Number(a / b))
        }
        // String concatenation (Text + Text → Text)
        (Value::Text(a), BinOp::Add, Value::Text(b)) => Ok(Value::Text(format!("{}{}", a, b))),
        // Array concatenation (Array + Array → Array, List variants too)
        (Value::Array(a), BinOp::Add, Value::Array(b)) => {
            let mut result = a.clone();
            result.extend(b.iter().cloned());
            Ok(Value::Array(result))
        }
        (Value::List(a), BinOp::Add, Value::List(b)) => {
            let mut result = a.clone();
            result.extend(b.iter().cloned());
            Ok(Value::List(result))
        }
        (Value::Array(a), BinOp::Add, Value::List(b))
        | (Value::List(a), BinOp::Add, Value::Array(b)) => {
            let mut result = a.clone();
            result.extend(b.iter().cloned());
            Ok(Value::Array(result))
        }
        // Numeric comparison
        (Value::Number(a), BinOp::Lt, Value::Number(b)) => Ok(Value::Bool(a < b)),
        (Value::Number(a), BinOp::Gt, Value::Number(b)) => Ok(Value::Bool(a > b)),
        (Value::Number(a), BinOp::Le, Value::Number(b)) => Ok(Value::Bool(a <= b)),
        (Value::Number(a), BinOp::Ge, Value::Number(b)) => Ok(Value::Bool(a >= b)),
        // Equality — works on all types
        (_, BinOp::Eq, _) => Ok(Value::Bool(values_equal(left, right))),
        (_, BinOp::Ne, _) => Ok(Value::Bool(!values_equal(left, right))),
        // Boolean logic
        (Value::Bool(a), BinOp::And, Value::Bool(b)) => Ok(Value::Bool(*a && *b)),
        (Value::Bool(a), BinOp::Or, Value::Bool(b)) => Ok(Value::Bool(*a || *b)),
        (_, BinOp::And, _) => Ok(Value::Bool(truthy_val(left) && truthy_val(right))),
        (_, BinOp::Or, _) => Ok(Value::Bool(truthy_val(left) || truthy_val(right))),
        _ => Err(RuntimeError::TypeError {
            expected: format!("compatible types for {:?}", op),
            got: format!("{} and {}", left, right),
        }),
    }
}

fn match_pattern(
    pattern: &Spanned<Pattern>,
    subject: &ConfidentValue,
) -> Option<Vec<(String, ConfidentValue)>> {
    match &pattern.node {
        Pattern::Wildcard => Some(vec![]),
        Pattern::Binding(name) => Some(vec![(name.clone(), subject.clone())]),
        Pattern::Constructor(name, sub_pats) => {
            match &subject.value {
                // Tagged record: { _type: "Winner", _value: { _0: val } }
                Value::Record(fields) => {
                    let type_match = fields
                        .get("_type")
                        .and_then(|t| match &t.value {
                            Value::Text(s) => Some(s.as_str()),
                            _ => None,
                        })
                        .map(|s| s == name)
                        .unwrap_or(false);
                    if !type_match {
                        return None;
                    }
                    let mut bindings = vec![];
                    if let Some(inner) = fields.get("_value") {
                        if let Value::Record(inner_fields) = &inner.value {
                            for (i, sub_pat) in sub_pats.iter().enumerate() {
                                let key = format!("_{}", i);
                                if let Some(val) = inner_fields.get(&key) {
                                    let mut sub_bindings = match_pattern(sub_pat, val)?;
                                    bindings.append(&mut sub_bindings);
                                }
                            }
                        }
                    }
                    Some(bindings)
                }
                // Simple tag: Value::Text("Continue") matches Constructor("Continue")
                Value::Text(s) if s == name => Some(vec![]),
                _ => None,
            }
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::mock::MockProvider;
    use crate::llm::registry::ProviderRegistry;
    use crate::parser;
    use crate::types::ConfidenceSource;

    async fn run_forge(source: &str) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
        run_forge_with_mock(
            source,
            MockProvider::new("mock").with_default("mock response"),
        )
        .await
    }

    async fn run_forge_with_mock(
        source: &str,
        mock: MockProvider,
    ) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
        let program = parser::parse(source).expect("parse failed");
        let mut registry = ProviderRegistry::new("mock");
        registry.register("mock", Arc::new(mock));
        let executor = TaskExecutor::new(program, Arc::new(registry), None);
        let result = executor.run().await;
        let outputs = executor.outputs();
        (result, outputs)
    }

    #[tokio::test]
    async fn test_say_template() {
        let (result, outputs) = run_forge(
            r#"
fn main
  say "hello world"
"#,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["hello world"]);
    }

    #[tokio::test]
    async fn test_bind_and_say() {
        let (result, outputs) = run_forge(
            r#"
fn main
  name = "FORGE"
  say "Hello, {name}!"
"#,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["Hello, FORGE!"]);
    }

    #[tokio::test]
    async fn test_template_escapes_render_as_control_characters() {
        let (result, outputs) = run_forge(
            r#"
fn main
  language = "rust"
  say "Line 1\nLanguage: {language}\tend\\"
"#,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["Line 1\nLanguage: rust\tend\\"]);
    }

    #[tokio::test]
    async fn test_give_returns_value() {
        let (result, _) = run_forge("fn main\n  give 42\n").await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Number(n) if (n - 42.0).abs() < f64::EPSILON));
    }

    #[tokio::test]
    async fn test_binop_arithmetic() {
        let (result, _) = run_forge(
            r#"
fn main
  x = 10 + 5
  y = x * 2
  give y
"#,
        )
        .await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Number(n) if (n - 30.0).abs() < f64::EPSILON));
    }

    #[tokio::test]
    async fn test_binop_comparison() {
        let (result, _) = run_forge("fn main\n  give 5 > 3\n").await;
        assert!(matches!(result.unwrap().value, Value::Bool(true)));
    }

    #[tokio::test]
    async fn test_unary_neg() {
        let (result, _) = run_forge("fn main\n  give -42\n").await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Number(n) if (n - -42.0).abs() < f64::EPSILON));
    }

    #[tokio::test]
    async fn test_unary_not() {
        let (result, _) = run_forge("fn main\n  give not true\n").await;
        assert!(matches!(result.unwrap().value, Value::Bool(false)));
    }

    #[tokio::test]
    async fn test_undefined_variable_error() {
        let (result, _) = run_forge("fn main\n  say foo\n").await;
        assert!(matches!(
            result,
            Err(RuntimeError::UndefinedVariable { .. })
        ));
    }

    #[tokio::test]
    async fn test_no_main_error() {
        let (result, _) = run_forge(
            r#"
task greet
  needs name: Text
  gives Text
  do
    say "hello"
"#,
        )
        .await;
        assert!(matches!(result, Err(RuntimeError::NoMainFunction)));
    }

    #[tokio::test]
    async fn test_array_literal() {
        let (result, _) = run_forge("fn main\n  give [1, 2, 3]\n").await;
        assert!(matches!(result.unwrap().value, Value::Array(ref v) if v.len() == 3));
    }

    #[tokio::test]
    async fn test_if_else_true_branch() {
        // fn main: i1=2sp for stmts, if body at i3=6sp, else at i2=4sp
        let src =
            "fn main\n  x = 10\n  if x > 5\n      say \"big\"\n    else\n      say \"small\"\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["big"]);
    }

    #[tokio::test]
    async fn test_if_else_false_branch() {
        let src =
            "fn main\n  x = 2\n  if x > 5\n      say \"big\"\n    else\n      say \"small\"\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["small"]);
    }

    #[tokio::test]
    async fn test_for_loop() {
        // for body at i3=6sp
        let src = "fn main\n  items = [1, 2, 3]\n  for item in items\n      say \"{item}\"\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["1", "2", "3"]);
    }

    #[tokio::test]
    async fn test_match_wildcard() {
        // match arms at i3=6sp
        let src = "fn main\n  x = \"hello\"\n  match x\n      _ -> say \"matched\"\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["matched"]);
    }

    #[tokio::test]
    async fn test_match_binding() {
        let src = "fn main\n  x = \"hello\"\n  match x\n      val -> say val\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["hello"]);
    }

    #[tokio::test]
    async fn test_task_call() {
        let (_, outputs) = run_forge(
            r#"
task greet
  needs name: Text
  gives Text
  do
    give "Hello, {name}!"

fn main
  result = greet("World")
  say result
"#,
        )
        .await;
        assert_eq!(outputs, vec!["Hello, World!"]);
    }

    #[tokio::test]
    async fn test_pure_call_deterministic() {
        let src = "pure add\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a + b\n\nfn main\n  give add(3, 4)\n";
        let (result, _) = run_forge(src).await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Number(n) if (n - 7.0).abs() < f64::EPSILON));
        assert_eq!(val.confidence, Some(1.0));
        assert!(matches!(val.source, ConfidenceSource::Deterministic));
    }

    #[tokio::test]
    async fn test_reason_mock() {
        let mock = MockProvider::new("mock").with_default("The answer is 42.");
        let (result, _) = run_forge_with_mock(
            r#"
fn main
  give reason "What is the meaning of life?"
"#,
            mock,
        )
        .await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Text(ref s) if s == "The answer is 42."));
        assert!(matches!(val.confidence, Some(c) if c > 0.0));
        assert!(matches!(val.source, ConfidenceSource::LLMDirect(_)));
    }

    #[tokio::test]
    async fn test_when_sure_branch() {
        let mock = MockProvider::new("mock").with_default("support");
        let (_, outputs) = run_forge_with_mock(
            r#"
use
  llm.classify

task classify_intent
  needs message: Text
  gives Text
  do
    result = classify message into ["buy", "support", "cancel"]
    when result.sure -> give result
    when result.unsure -> give "unclear"
    else -> give "unknown"

fn main
  out = classify_intent("help me")
  say out
"#,
            mock,
        )
        .await;
        assert_eq!(outputs, vec!["support"]);
    }

    #[tokio::test]
    async fn test_when_else_branch() {
        let mock = MockProvider::new("mock")
            .with_default("I'm not sure, I think it might be possibly something, I don't know, it depends, unclear");
        let (_, outputs) = run_forge_with_mock(
            r#"
use
  llm.classify

task classify_intent
  needs message: Text
  gives Text
  do
    result = classify message into ["buy", "support", "cancel"]
    when result.sure -> give result
    else -> give "unknown"

fn main
  out = classify_intent("help")
  say out
"#,
            mock,
        )
        .await;
        assert_eq!(outputs, vec!["unknown"]);
    }

    #[tokio::test]
    async fn test_string_equality() {
        let src = "fn main\n  x = \"hello\"\n  if x == \"hello\"\n      say \"yes\"\n    else\n      say \"no\"\n";
        let (_, outputs) = run_forge(src).await;
        assert_eq!(outputs, vec!["yes"]);
    }

    #[tokio::test]
    async fn test_boolean_logic() {
        let (result, _) = run_forge("fn main\n  give true and false\n").await;
        assert!(matches!(result.unwrap().value, Value::Bool(false)));
    }

    #[tokio::test]
    async fn test_division_by_zero() {
        let (result, _) = run_forge("fn main\n  give 1 / 0\n").await;
        assert!(matches!(result, Err(RuntimeError::DivisionByZero)));
    }

    #[tokio::test]
    async fn test_text_concat() {
        let (result, _) = run_forge(
            r#"fn main
  give "hello" + " " + "world"
"#,
        )
        .await;
        assert!(matches!(result.unwrap().value, Value::Text(ref s) if s == "hello world"));
    }

    #[tokio::test]
    async fn test_try_or() {
        let (result, _) = run_forge("fn main\n  give try undefined_var or 42\n").await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Number(n) if (n - 42.0).abs() < f64::EPSILON));
    }

    // ── Flow tests ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_flow_single_stage() {
        let (result, outputs) = run_forge(
            r#"
flow greetflow
  needs name: Text
  gives Text

  stage greet
    give "Hello, {name}!"

fn main
  result = greetflow("World")
  say result
"#,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["Hello, World!"]);
    }

    #[tokio::test]
    async fn test_flow_multi_wave_with_deps() {
        let (result, outputs) = run_forge(
            r#"
flow pipeline
  needs input: Text
  gives Text

  stage first
    msg = "{input} processed"

  stage second
    needs first.*
    give "{first.msg} and refined"

fn main
  result = pipeline("data")
  say result
"#,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["data processed and refined"]);
    }

    #[tokio::test]
    async fn test_flow_parallel_independent_stages() {
        let (result, _) = run_forge(
            r#"
flow parallel
  needs x: Text
  gives Text

  stage a
    val = "A:{x}"

  stage b
    val = "B:{x}"

  stage combine
    needs a.val, b.val
    give "{a.val}+{b.val}"

fn main
  give parallel("test")
"#,
        )
        .await;
        let val = result.unwrap();
        assert!(matches!(val.value, Value::Text(ref s) if s == "A:test+B:test"));
    }

    #[tokio::test]
    async fn test_flow_with_llm_reason() {
        let mock = MockProvider::new("mock")
            .with_response("synthesize", "synthesis result")
            .with_default("other response");
        let (result, outputs) = run_forge_with_mock(
            r#"
flow analyze
  needs topic: Text
  gives Text

  stage gather
    info = "facts about {topic}"

  stage synthesize
    needs gather.*
    give reason "synthesize {gather.info}"

fn main
  result = analyze("AI")
  say result
"#,
            mock,
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outputs, vec!["synthesis result"]);
    }

    #[tokio::test]
    async fn test_flow_cycle_detection() {
        let (result, _) = run_forge(
            r#"
flow cyclic
  needs x: Text
  gives Text

  stage a
    needs b.*
    val = "a"

  stage b
    needs a.*
    val = "b"

fn main
  give cyclic("test")
"#,
        )
        .await;
        assert!(matches!(result, Err(RuntimeError::FlowError(ref msg)) if msg.contains("cycle")));
    }

    // ── run owner (#639) ─────────────────────────────────────────────

    /// Decision 7: an emit from an executor whose run is stopping, or whose
    /// lifecycle has terminated, publishes nothing — even though it takes the
    /// bus lock. A subscriber the run does not own stands in for the run's
    /// events.
    #[tokio::test]
    async fn emit_after_the_stop_publishes_nothing() {
        use crate::runtime::agent_lifecycle::AgentLifecycle;
        use crate::runtime::correlation_driver::CorrelationDriver;
        use crate::runtime::event_bus::EventBus;
        use crate::runtime::instance_registry::InstanceRegistry;
        use crate::runtime::storage::ForgeStorage;
        use crate::runtime::task_owner::RunOwner;
        use tokio::sync::mpsc;

        let bus = EventBus::new_shared(None);
        let (tx, mut rx) = mpsc::channel(8);
        bus.write()
            .await
            .subscribe_into("Ping", "outside", None, tx);

        let mut providers = ProviderRegistry::new("mock");
        providers.register("mock", Arc::new(MockProvider::new("mock")));
        let program = parser::parse("fn main\n  say \"x\"\n").expect("parse failed");

        let owner = RunOwner::new();
        let executor = TaskExecutor::new(program, Arc::new(providers), None)
            .with_event_bus(bus.clone())
            .with_run_owner(owner.clone());
        executor
            .emit_precomputed("Ping", Vec::new(), HashMap::new())
            .await
            .expect("a live run must emit");
        assert!(
            rx.try_recv().is_ok(),
            "the live run published nothing, so the check below is vacuous"
        );

        owner.seal();
        executor
            .emit_precomputed("Ping", Vec::new(), HashMap::new())
            .await
            .expect("a stopped emit is not an error");
        assert!(rx.try_recv().is_err(), "a stopped run published an event");

        // The lifecycle operand holds on its own: an unsealed owner with a
        // terminated lifecycle must not publish either.
        let dir = tempfile::tempdir().expect("temp dir");
        let storage =
            Arc::new(ForgeStorage::open(&dir.path().join("emit-test.redb")).expect("storage"));
        let lifecycle = Arc::new(AgentLifecycle::new(
            Arc::new(HashMap::new()),
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new())),
            bus.clone(),
            None,
            None,
        ));
        lifecycle.terminate();
        let executor = executor
            .with_run_owner(RunOwner::new())
            .with_correlation(CorrelationDriver::new(storage, Vec::new()), lifecycle);
        executor
            .emit_precomputed("Ping", Vec::new(), HashMap::new())
            .await
            .expect("a terminated emit is not an error");
        assert!(
            rx.try_recv().is_err(),
            "a terminated lifecycle published an event"
        );
    }

    #[tokio::test]
    async fn emit_precomputed_refuses_reserved_warden_events() {
        use crate::runtime::event_bus::EventBus;
        use tokio::sync::mpsc;

        let mut providers = ProviderRegistry::new("mock");
        providers.register("mock", Arc::new(MockProvider::new("mock")));

        // No bus: still refused as a reserved name, not the fallback
        // "emit outside agent" error.
        let program = parser::parse("fn main\n  say \"x\"\n").expect("parse failed");
        let busless = TaskExecutor::new(program, Arc::new(providers), None);
        let err = busless
            .emit_precomputed("WardenRestarted", Vec::new(), HashMap::new())
            .await
            .expect_err("a reserved event must be refused");
        assert!(
            matches!(err, RuntimeError::Unsupported(ref msg) if msg.contains("WardenRestarted") && msg.contains("reserved")),
            "{err:?}"
        );

        // With a bus: refused before publishing anything.
        let bus = EventBus::new_shared(None);
        let (tx, mut rx) = mpsc::channel(8);
        bus.write()
            .await
            .subscribe_into("WardenEscalated", "outside", None, tx);
        let mut providers = ProviderRegistry::new("mock");
        providers.register("mock", Arc::new(MockProvider::new("mock")));
        let program = parser::parse("fn main\n  say \"x\"\n").expect("parse failed");
        let executor =
            TaskExecutor::new(program, Arc::new(providers), None).with_event_bus(bus.clone());
        let err = executor
            .emit_precomputed("WardenEscalated", Vec::new(), HashMap::new())
            .await
            .expect_err("a reserved event must be refused");
        assert!(
            matches!(err, RuntimeError::Unsupported(ref msg) if msg.contains("WardenEscalated") && msg.contains("reserved")),
            "{err:?}"
        );
        assert!(rx.try_recv().is_err(), "a reserved event was published");
    }

    // ── flow wave publish gates (#741) ───────────────────────────────

    /// A publish that has begun when the wave ends keeps the gate lock, so the
    /// wave's close waits for it and the event is delivered once.
    #[test]
    fn publish_that_began_when_the_wave_ends_is_delivered_once() {
        use std::sync::mpsc;

        let gate = PublishGate::new();
        let close_guard = PublishGateGuard(gate.clone());
        let (begun_tx, begun_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (order_tx, order_rx) = mpsc::channel();
        let publisher_gate = gate.clone();
        let publisher_order = order_tx.clone();
        let publisher = std::thread::spawn(move || {
            let open = publisher_gate.lock_open().expect("gate starts open");
            begun_tx.send(()).expect("signal publish begun");
            release_rx.recv().expect("test releases publish");
            publisher_order
                .send("published")
                .expect("note publish before the guard drops");
            drop(open);
            1usize
        });
        begun_rx.recv().expect("publish must begin");

        let closer = std::thread::spawn(move || {
            drop(close_guard);
            order_tx.send("closed").expect("note close after the drop");
        });

        release_tx.send(()).expect("release publish");
        assert_eq!(
            publisher.join().expect("publisher thread"),
            1,
            "the in-progress publish is delivered once"
        );
        closer.join().expect("closer thread");
        let order: Vec<&str> = order_rx.try_iter().collect();
        assert_eq!(
            order,
            vec!["published", "closed"],
            "the close must wait for the in-progress publish"
        );
        assert!(gate.lock_open().is_err(), "the gate must be closed");
    }

    /// An emit behind a closed gate ends with an error, records no overflow and
    /// delivers and traces nothing, even with a full inbox.
    #[tokio::test]
    async fn emit_behind_a_closed_gate_records_no_overflow_and_no_delivery() {
        use crate::runtime::event_bus::{EventBus, EventPayload};
        use tokio::sync::mpsc;

        let tracer = Tracer::with_capture();
        let bus = EventBus::new_shared(Some(tracer.clone()));
        let (tx, mut rx) = mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Item", "full", None, tx.clone());
        tx.try_send(EventPayload {
            event_name: "Item".to_string(),
            args: Vec::new(),
            source_agent: "prefill".to_string(),
            fields: HashMap::new(),
        })
        .expect("prefill full inbox");

        let mut providers = ProviderRegistry::new("mock");
        providers.register("mock", Arc::new(MockProvider::new("mock")));
        let program = parser::parse("fn main\n  say \"x\"\n").expect("parse failed");
        let gate = PublishGate::new();
        gate.close();
        let executor = TaskExecutor::new(program, Arc::new(providers), Some(tracer.clone()))
            .with_event_bus(bus.clone());

        let err = ACTIVE_PUBLISH_GATES
            .scope(vec![gate], async {
                executor
                    .emit_precomputed("Item", Vec::new(), HashMap::new())
                    .await
            })
            .await
            .expect_err("a closed gate must refuse the emit");
        assert!(matches!(err, RuntimeError::FlowError(_)), "{err:?}");
        assert!(
            executor.emit_overflow.get().is_none(),
            "a closed gate recorded an overflow"
        );
        assert!(
            bus.read().await.overflow_error().is_none(),
            "a closed gate recorded a bus overflow"
        );
        assert!(
            tracer.captured_log().iter().all(|(name, value)| {
                (name != "event_emit" && name != "event_delivery_failed")
                    || value["event_name"] != "Item"
            }),
            "a closed gate traced a publish"
        );
        let prefill = rx.try_recv().expect("prefill stays in the inbox");
        assert_eq!(prefill.source_agent, "prefill");
        assert!(rx.try_recv().is_err(), "a closed gate delivered an event");
    }

    /// The stage scope of a wave carries the outer task's gates too: work
    /// started inline in a stage (an executor with no gates of its own) that
    /// calls a two-stage flow must refuse its stages' emits behind a closed
    /// outer gate even while the inner wave's own gate is open.
    #[tokio::test]
    async fn inner_flow_stage_scope_inherits_a_closed_outer_wave_gate() {
        use crate::runtime::event_bus::EventBus;
        use tokio::sync::mpsc;

        let source = r#"use
  llm.reason

event Item
  n: Number

flow inner
  gives Text

  stage one
    result = reason "one probe"
    emit Item(n: 1)
    give result

  stage two
    result = reason "two probe"
    emit Item(n: 2)
    give result
"#;
        let program = parser::parse(source).expect("parse failed");
        let flow_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Flow(flow) => Some(flow.clone()),
                _ => None,
            })
            .expect("flow declaration");
        let tracer = Tracer::with_capture();
        let bus = EventBus::new_shared(Some(tracer.clone()));
        let (tx, mut rx) = mpsc::channel(4);
        bus.write()
            .await
            .subscribe_into("Item", "outside", None, tx);
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(MockProvider::new("mock").with_default("mock response")),
        );
        let executor = TaskExecutor::new(program, Arc::new(providers), Some(tracer.clone()))
            .with_event_bus(bus.clone());
        let outer_gate = PublishGate::new();
        outer_gate.close();

        let result = ACTIVE_PUBLISH_GATES
            .scope(vec![outer_gate], async {
                executor.call_flow(&flow_decl, Vec::new()).await
            })
            .await;
        assert!(
            result.is_err(),
            "an inner stage behind a closed outer gate must fail its emit"
        );
        assert!(
            rx.try_recv().is_err(),
            "an inner stage behind a closed outer gate published an event"
        );
        assert!(
            !tracer
                .captured_log()
                .iter()
                .any(|(name, value)| name == "event_emit" && value["event_name"] == "Item"),
            "an inner stage behind a closed outer gate traced an emit"
        );
        assert!(bus.read().await.overflow_error().is_none());
    }

    // ── split / join tests ──────────────────────────────────────────

    #[tokio::test]
    async fn test_split_basic() {
        let (result, outputs) = run_forge(
            r#"
fn main
  text = "a,b,c"
  parts = text.split(",")
  say parts.length
  for p in parts
      say p
"#,
        )
        .await;
        assert!(result.is_ok(), "split failed: {:?}", result.err());
        assert_eq!(outputs, vec!["3", "a", "b", "c"]);
    }

    #[tokio::test]
    async fn test_split_newline() {
        let (result, outputs) = run_forge(
            r#"
fn main
  text = "line one
line two
line three"
  parts = text.split("\n")
  say parts.length
"#,
        )
        .await;
        assert!(result.is_ok(), "split newline failed: {:?}", result.err());
        assert_eq!(outputs, vec!["3"]);
    }

    #[tokio::test]
    async fn test_split_no_match() {
        let (result, outputs) = run_forge(
            r#"
fn main
  text = "no delimiter here"
  parts = text.split(",")
  say parts.length
"#,
        )
        .await;
        assert!(result.is_ok(), "split no match failed: {:?}", result.err());
        assert_eq!(outputs, vec!["1"]);
    }

    #[tokio::test]
    async fn test_join_basic() {
        let (result, outputs) = run_forge(
            r#"
fn main
  text = "a,b,c"
  parts = text.split(",")
  joined = parts.join(" | ")
  say joined
"#,
        )
        .await;
        assert!(result.is_ok(), "join failed: {:?}", result.err());
        assert_eq!(outputs, vec!["a | b | c"]);
    }

    #[tokio::test]
    async fn test_split_join_roundtrip() {
        let (result, outputs) = run_forge(
            r#"
fn main
  original = "hello world foo"
  parts = original.split(" ")
  back = parts.join(" ")
  say back
"#,
        )
        .await;
        assert!(result.is_ok(), "roundtrip failed: {:?}", result.err());
        assert_eq!(outputs, vec!["hello world foo"]);
    }

    #[tokio::test]
    async fn split_delimiter_type_error_prints_record_with_display() {
        let (result, _) = run_forge(
            r#"type Rec
  a: Text
  b: Text
  c: Text
  d: Text
  e: Text
  f: Text
  g: Text
  h: Text

fn main
  text = "a,b"
  r = Rec(a: "A", b: "B", c: "C", d: "D", e: "E", f: "F", g: "G", h: "H")
  parts = text.split(r)
  say parts.length
"#,
        )
        .await;
        match result {
            Err(RuntimeError::TypeError { expected, got }) => {
                assert_eq!(expected, "Text delimiter");
                assert_eq!(got, "Rec\nA\nB\nC\nD\nE\nF\nG\nH");
            }
            other => panic!("expected TypeError, got {other:?}"),
        }
    }

    // ── #479: run-summary counters ───────────────────────────────────────────

    /// Run `source` with a counting tracer and return the run counters.
    async fn counting_run(source: &str) -> Arc<crate::tracer::RunStats> {
        let program = parser::parse(source).expect("parse failed");
        let mut registry = ProviderRegistry::new("mock");
        registry.register(
            "mock",
            Arc::new(MockProvider::new("mock").with_default("mock response")),
        );
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        let executor = TaskExecutor::new(program, Arc::new(registry), Some(tracer));
        executor.run().await.expect("program should run");
        stats
    }

    /// The run summary reports tokens, so an LLM call must record its tokens
    /// alongside its cost, not its cost alone (#479).
    #[tokio::test]
    async fn llm_call_tokens_land_in_the_run_cost_tracker() {
        let program = parser::parse(
            r#"
use
  llm.reason

fn main
  answer = reason "Echo"
  say "{answer}"
"#,
        )
        .expect("parse failed");
        let mut registry = ProviderRegistry::new("mock");
        registry.register(
            "mock",
            Arc::new(MockProvider::new("mock").with_default("mock response")),
        );
        let tracker = crate::llm::cost_tracker::CostTracker::new(None, 100);
        let executor =
            TaskExecutor::new(program, Arc::new(registry), None).with_cost_tracker(tracker.clone());
        executor.run().await.expect("program should run");

        let summary = tracker.summary();
        assert!(summary.total_tokens_in > 0, "input tokens must be recorded");
        assert!(
            summary.total_tokens_out > 0,
            "output tokens must be recorded"
        );
    }

    /// Pool workers build their own executors from the parent's tracer, so
    /// their LLM calls must land in the run counters (#479).
    #[tokio::test]
    async fn pool_worker_llm_calls_land_in_run_stats() {
        let stats = counting_run(
            r#"
use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    answer = reason "Echo: {input}"
    give "done"

pool workers
  workers: Worker * 2
  strategy: all

fn main
  result = workers.send("go", "x")
  say "pool done"
"#,
        )
        .await;
        assert_eq!(stats.llm_calls(), 2, "both pool workers must be counted");
    }

    /// A spawned child builds its own executor from the parent's tracer, so its
    /// LLM calls must land in the run counters (#479).
    #[tokio::test]
    async fn spawned_child_llm_calls_land_in_run_stats() {
        let stats = counting_run(
            r#"
use
  llm.reason

agent talker
  on start
    answer = reason "Echo"
    say "child {answer}"

  if stuck for 3 turns
    escalate to human

fn main
  spawn talker as "t"
"#,
        )
        .await;
        assert_eq!(
            stats.llm_calls(),
            1,
            "the spawned child's LLM call must be counted"
        );
    }

    // ── #779: session text coercion ────────────────────────────────────────

    fn test_executor() -> TaskExecutor {
        let program = parser::parse("fn main\n  say \"x\"\n").expect("parse failed");
        let mut registry = ProviderRegistry::new("mock");
        registry.register(
            "mock",
            Arc::new(MockProvider::new("mock").with_default("mock")),
        );
        TaskExecutor::new(program, Arc::new(registry), None)
    }

    fn text_confident(text: &str, confidence: f32) -> ConfidentValue {
        ConfidentValue::from_skill(Value::Text(text.to_string()), confidence)
    }

    fn agent_result_with_fields(
        plan: &str,
        patch_summary: &str,
        confidence: f64,
    ) -> ConfidentValue {
        let mut fields = HashMap::new();
        fields.insert("plan".to_string(), text_confident(plan, 0.7));
        fields.insert(
            "patch_summary".to_string(),
            text_confident(patch_summary, 0.7),
        );
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Number(confidence)),
        );
        ConfidentValue::from_agent_result(fields)
    }

    fn agent_result_with_verification(
        status: VerificationStatus,
        risk_class: RiskClass,
    ) -> ConfidentValue {
        let verification = VerificationResult {
            status,
            claims: Vec::new(),
            evidence: Vec::new(),
            contradictions: Vec::new(),
            risk_class,
        };
        let mut metadata = HashMap::new();
        metadata.insert(
            "verification".to_string(),
            ConfidentValue::deterministic(verification.to_value()),
        );
        let mut fields = HashMap::new();
        fields.insert("plan".to_string(), text_confident("done", 0.7));
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Number(0.9)),
        );
        fields.insert(
            "metadata".to_string(),
            ConfidentValue::deterministic(Value::Record(metadata)),
        );
        ConfidentValue::from_agent_result(fields)
    }

    #[test]
    fn coerce_session_result_to_agent_result_keeps_unknown() {
        let executor = test_executor();
        let result = executor.coerce_session_result_to_agent_result(
            ConfidentValue::unknown(Value::Text("done".into())),
            0.0,
        );
        assert_eq!(result.confidence, None);
        assert!(!result.sure());
        let confidence_field = |result: &ConfidentValue| match &result.value {
            Value::Record(fields) => fields["confidence"].clone(),
            _ => panic!("expected Record"),
        };
        let field = confidence_field(&result);
        assert_eq!(field.confidence, None);
        assert!(matches!(field.value, Value::Unit));
        assert_eq!(
            crate::cli_output::value_json(&field.value),
            serde_json::Value::Null
        );

        // A second conversion keeps both the field and the record unknown.
        let result = executor.coerce_session_result_to_agent_result(result, 0.0);
        assert_eq!(result.confidence, None);
        let field = confidence_field(&result);
        assert_eq!(field.confidence, None);
        assert!(matches!(field.value, Value::Unit));

        let coerced_text = executor.coerce_session_result_to_text(result);
        assert_eq!(coerced_text.confidence, None);
    }

    #[test]
    fn coerce_session_result_to_agent_result_keeps_unknown_record() {
        let executor = test_executor();
        let confidence_field = |result: &ConfidentValue| match &result.value {
            Value::Record(fields) => fields["confidence"].clone(),
            _ => panic!("expected Record"),
        };
        for with_number in [false, true] {
            let mut fields = HashMap::new();
            fields.insert("plan".to_string(), text_confident("done", 0.7));
            fields.insert(
                "cost_usd".to_string(),
                ConfidentValue::deterministic(Value::Number(0.0)),
            );
            if with_number {
                fields.insert(
                    "confidence".to_string(),
                    ConfidentValue::deterministic(Value::Number(0.9)),
                );
            }
            let mut result = ConfidentValue::unknown(Value::Record(fields));
            for pass in 0..2 {
                result = executor.coerce_session_result_to_agent_result(result, 0.12);
                assert_eq!(result.confidence, None, "pass {pass} number {with_number}");
                assert_eq!(result.source, ConfidenceSource::Unknown);
                let field = confidence_field(&result);
                if with_number {
                    assert!(matches!(field.value, Value::Number(n) if (n - 0.9).abs() < 1e-9));
                    assert_eq!(field.confidence, Some(1.0));
                } else {
                    assert!(matches!(field.value, Value::Unit));
                    assert_eq!(field.confidence, None);
                }
            }
        }
    }

    #[test]
    fn coerce_session_result_to_agent_result_known_record_matches_base() {
        let executor = test_executor();
        let fields = |confidence: Option<ConfidentValue>| {
            let mut fields = HashMap::new();
            fields.insert("plan".to_string(), text_confident("done", 0.7));
            fields.insert(
                "cost_usd".to_string(),
                ConfidentValue::from_skill(Value::Number(0.1), 0.85),
            );
            if let Some(cv) = confidence {
                fields.insert("confidence".to_string(), cv);
            }
            fields
        };

        let existing = ConfidentValue::from_llm(
            Value::Record(fields(Some(ConfidentValue::deterministic(Value::Number(
                0.9,
            ))))),
            0.6,
        );
        let coerced = executor.coerce_session_result_to_agent_result(existing, 0.25);
        assert_eq!(coerced.confidence, Some(0.9));
        assert_eq!(coerced.source, ConfidenceSource::Derived(0.9));
        let Value::Record(record) = &coerced.value else {
            panic!("expected Record");
        };
        assert!(matches!(record["cost_usd"].value, Value::Number(n) if n == 0.25));
        assert_eq!(record["cost_usd"].confidence, Some(1.0));
        assert!(matches!(record["confidence"].value, Value::Number(n) if n == 0.9));
        assert_eq!(record["confidence"].confidence, Some(1.0));
        assert_eq!(record["plan"].confidence, Some(0.7));

        let missing = ConfidentValue::from_llm(Value::Record(fields(None)), 0.6);
        let coerced = executor.coerce_session_result_to_agent_result(missing, 0.25);
        assert_eq!(coerced.confidence, Some(0.6));
        assert_eq!(coerced.source, ConfidenceSource::Derived(0.6));
        let Value::Record(record) = &coerced.value else {
            panic!("expected Record");
        };
        assert!(matches!(record["confidence"].value, Value::Number(n) if (n - 0.6).abs() < 1e-6));
        assert_eq!(record["confidence"].confidence, Some(1.0));
    }

    #[test]
    fn coerce_session_result_to_text_uses_plan_for_agent_result() {
        let result = agent_result_with_fields("done", "patched", 0.9);
        let coerced = test_executor().coerce_session_result_to_text(result);
        assert_eq!(coerced.value.to_string(), "done");
        assert_eq!(coerced.confidence, Some(0.9));
        assert!(matches!(coerced.value, Value::Text(_)));
    }

    #[test]
    fn coerce_session_result_to_text_falls_back_to_patch_summary() {
        let result = agent_result_with_fields("", "patched", 0.9);
        let coerced = test_executor().coerce_session_result_to_text(result);
        assert_eq!(coerced.value.to_string(), "patched");
        assert_eq!(coerced.confidence, Some(0.9));
    }

    #[test]
    fn coerce_session_result_to_text_is_empty_when_agent_result_has_no_answer() {
        let result = agent_result_with_fields("", "", 0.9);
        let coerced = test_executor().coerce_session_result_to_text(result);
        assert_eq!(coerced.value.to_string(), "");
        assert_eq!(coerced.confidence, Some(0.9));
    }

    #[test]
    fn coerce_session_result_to_text_formats_other_records() {
        let mut fields = HashMap::new();
        fields.insert("alpha".to_string(), text_confident("one", 0.7));
        fields.insert("beta".to_string(), text_confident("two", 0.7));
        let result = ConfidentValue::from_skill(Value::Record(fields), 0.75);
        let coerced = test_executor().coerce_session_result_to_text(result);
        assert_eq!(coerced.value.to_string(), "one\ntwo");
        assert_eq!(coerced.confidence, Some(0.75));
    }

    #[test]
    fn coerce_session_result_to_text_keeps_text_and_other_values() {
        let executor = test_executor();
        let text = text_confident("already text", 0.85);
        let coerced_text = executor.coerce_session_result_to_text(text);
        assert_eq!(coerced_text.value.to_string(), "already text");
        assert_eq!(coerced_text.confidence, Some(0.85));
        assert!(matches!(
            coerced_text.source,
            ConfidenceSource::SkillInvocation(_)
        ));

        let number = ConfidentValue::from_skill(Value::Number(42.5), 0.85);
        let coerced_number = executor.coerce_session_result_to_text(number);
        assert_eq!(coerced_number.value.to_string(), "42.5");
        assert_eq!(coerced_number.confidence, Some(0.85));
    }

    #[test]
    fn verification_gate_is_unchanged_for_record_and_text_forms() {
        let executor = test_executor();

        let contradicted =
            agent_result_with_verification(VerificationStatus::Contradicted, RiskClass::FileSystem);
        assert!(TaskExecutor::check_verification_gate(
            &contradicted,
            RiskClass::ExternalSideEffect
        )
        .is_err());
        let contradicted_text = executor.coerce_session_result_to_text(contradicted);
        assert!(TaskExecutor::check_verification_gate(
            &contradicted_text,
            RiskClass::ExternalSideEffect
        )
        .is_ok());

        let verified =
            agent_result_with_verification(VerificationStatus::Verified, RiskClass::Informational);
        assert!(TaskExecutor::check_verification_gate(&verified, RiskClass::FileSystem).is_ok());
        let verified_text = executor.coerce_session_result_to_text(verified);
        assert!(
            TaskExecutor::check_verification_gate(&verified_text, RiskClass::FileSystem).is_ok()
        );
    }

    #[test]
    fn failure_wins_prefers_terminal_errors_in_either_declaration_order() {
        let ordinary = RuntimeError::LLMError("stage failed".to_string());
        let retry_limit = RuntimeError::RetryLimitExceeded {
            warden: "boss".to_string(),
            agent: "worker".to_string(),
            retries: 2,
            window: "10s".to_string(),
        };
        let storage = RuntimeError::Storage {
            key: "agent:worker".to_string(),
            message: "write failed".to_string(),
        };
        let budget = RuntimeError::BudgetExceeded {
            spent: 2.0,
            budget: 1.0,
        };
        let refusal = RuntimeError::FlowError(SPAWN_REFUSED.to_string());
        // A terminal error wins over an ordinary one in both declaration
        // orders: a later terminal replaces an earlier ordinary, and an
        // earlier terminal is not replaced by a later ordinary.
        for (terminal, label) in [(&retry_limit, "retry limit"), (&storage, "storage")] {
            assert!(
                TaskExecutor::failure_wins(Some(&(0, ordinary.clone())), 1, terminal),
                "{label} must win over an earlier ordinary error"
            );
            assert!(
                !TaskExecutor::failure_wins(Some(&(0, terminal.clone())), 1, &ordinary),
                "{label} must not be replaced by a later ordinary error"
            );
        }
        // A stop refusal is a consequence, never a terminal error: it
        // loses to a budget error in both declaration orders.
        assert!(
            !TaskExecutor::failure_wins(Some(&(0, budget.clone())), 1, &refusal),
            "a refusal must not replace an earlier budget error"
        );
        assert!(
            TaskExecutor::failure_wins(Some(&(0, refusal.clone())), 1, &budget),
            "a budget error must win over an earlier refusal"
        );
        // A refusal wins over an ordinary error in both orders.
        assert!(TaskExecutor::failure_wins(
            Some(&(0, ordinary.clone())),
            1,
            &refusal
        ));
        assert!(!TaskExecutor::failure_wins(
            Some(&(0, refusal.clone())),
            1,
            &ordinary
        ));
        // Within one class the lowest declared stage wins.
        assert!(TaskExecutor::failure_wins(
            Some(&(1, ordinary.clone())),
            0,
            &ordinary
        ));
        assert!(!TaskExecutor::failure_wins(
            Some(&(0, ordinary.clone())),
            1,
            &ordinary
        ));
        assert!(TaskExecutor::failure_wins(None, 0, &ordinary));
    }
}
