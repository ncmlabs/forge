// FORGE agent process — issue #11
// Stateful agents with memory, handler dispatch, stuck detection,
// state machines, timers, events, and requires guards.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use uuid::Uuid;

use crate::ast::*;
use crate::llm::registry::ProviderRegistry;
use crate::runtime::confidence::{min_confidence, ConfidentValue, Value};
use crate::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use crate::runtime::executor::{Env, ProgramStop, RuntimeError, SourceFiles, TaskExecutor};
use crate::runtime::instance_registry::{InstanceRegistry, SharedProcessState};
use crate::runtime::knowledge_store::{resolve_store_config, KnowledgeStore, SharedKnowledgeStore};
use crate::runtime::memory::AgentMemory;
use crate::runtime::state_machine::StateMachine;
use crate::runtime::task_owner::{spawn_refused, RunOwner};
use crate::runtime::timer_engine::{TimerEngine, TimerFired};
use crate::tracer::{AgentIdentity, Tracer};

/// Map positional pool arguments to handler bindings: each argument binds to
/// `arg_N` and to its name in the list from [`positional_handler_names`].
pub(crate) fn positional_handler_params(
    handler: Option<&OnHandler>,
    event: Option<&EventDecl>,
    args: &[ConfidentValue],
) -> HashMap<String, ConfidentValue> {
    let names = positional_handler_names(event, handler.map_or(&[], |h| &h.params));
    let mut params = HashMap::new();
    for (i, arg) in args.iter().enumerate() {
        params.insert(format!("arg_{}", i), arg.clone());
        if let Some(name) = names.get(i) {
            params.insert((*name).to_string(), arg.clone());
        }
    }
    params
}

// ── Timer Manager ────────────────────────────────────────────────────────────

/// Timer state for synchronous tracking. Issue #20 adds async tokio timers.
#[derive(Debug, Clone, PartialEq)]
pub enum TimerState {
    Idle,
    Running,
    Expired,
}

/// Basic timer state manager.
#[derive(Debug, Clone)]
pub struct TimerManager {
    timers: HashMap<String, TimerState>,
}

impl TimerManager {
    pub fn new(timer_fields: &[Spanned<TimerField>]) -> Self {
        let mut timers = HashMap::new();
        for tf in timer_fields {
            timers.insert(tf.node.name.node.clone(), TimerState::Idle);
        }
        Self { timers }
    }

    pub fn empty() -> Self {
        Self {
            timers: HashMap::new(),
        }
    }

    pub fn start(&mut self, name: &str) -> Result<(), RuntimeError> {
        if let Some(state) = self.timers.get_mut(name) {
            *state = TimerState::Running;
            Ok(())
        } else {
            Err(RuntimeError::Unsupported(format!(
                "unknown timer: {}",
                name
            )))
        }
    }

    pub fn cancel(&mut self, name: &str) -> Result<(), RuntimeError> {
        if let Some(state) = self.timers.get_mut(name) {
            *state = TimerState::Idle;
            Ok(())
        } else {
            Err(RuntimeError::Unsupported(format!(
                "unknown timer: {}",
                name
            )))
        }
    }

    pub fn reset(&mut self, name: &str) -> Result<(), RuntimeError> {
        if let Some(state) = self.timers.get_mut(name) {
            *state = TimerState::Running;
            Ok(())
        } else {
            Err(RuntimeError::Unsupported(format!(
                "unknown timer: {}",
                name
            )))
        }
    }

    pub fn state(&self, name: &str) -> Option<&TimerState> {
        self.timers.get(name)
    }

    /// Return all timer names and their current states (for introspection).
    pub fn all_states(&self) -> &HashMap<String, TimerState> {
        &self.timers
    }

    /// Mark a timer as expired (for testing and future async integration).
    pub fn expire(&mut self, name: &str) {
        if let Some(state) = self.timers.get_mut(name) {
            *state = TimerState::Expired;
        }
    }
}

// ── Event Sink ───────────────────────────────────────────────────────────────

/// A single emitted event with named fields for filter access.
#[derive(Debug, Clone)]
pub struct EmittedEvent {
    pub name: String,
    pub args: Vec<ConfidentValue>,
    pub fields: HashMap<String, ConfidentValue>,
}

/// Collects side effects (emitted events, escalations, forwards) for testing
/// and wiring to EventBus (issue #19).
#[derive(Debug, Clone, Default)]
pub struct EventSink {
    pub emitted: Vec<EmittedEvent>,
    pub escalations: Vec<String>,
    pub forwards: Vec<(ConfidentValue, ConfidentValue)>,
}

impl EventSink {
    pub fn new() -> Self {
        Self::default()
    }
}

// ── Warden Signal ───────────────────────────────────────────────────────────

/// Signal from a managed agent to its warden.
#[derive(Debug, Clone)]
pub enum AgentSignal {
    Stuck {
        agent_name: String,
    },
    Timeout {
        agent_name: String,
    },
    Hallucination {
        agent_name: String,
        detail: String,
    },
    Contradiction {
        agent_name: String,
        detail: String,
        severity: String,
    },
    BudgetExceeded {
        agent_name: String,
        detail: String,
    },
    Crash {
        agent_name: String,
    },
    /// System shutdown: stop every managed agent and leave the supervision
    /// loop without treating it as a failure.
    Shutdown,
    /// A signal a process sent about itself, tagged with the instance that
    /// sent it (#679). The warden drops it once that instance is no longer
    /// the current one under the inner signal's name; an unwrapped signal is
    /// an external injection and targets the current instance. `nudges` is
    /// the number of nudges the sender's context had when a `Stuck` or
    /// `Hallucination` report arose: after the warden nudges the instance, one
    /// with an older number belongs to the previous episode and is dropped.
    /// The other signals do not use it.
    From {
        origin: Uuid,
        nudges: u64,
        signal: Box<AgentSignal>,
    },
}

impl AgentSignal {
    /// The agent this signal is about, if it names one.
    pub fn agent_name(&self) -> Option<&str> {
        match self {
            AgentSignal::Stuck { agent_name }
            | AgentSignal::Timeout { agent_name }
            | AgentSignal::Crash { agent_name }
            | AgentSignal::Hallucination { agent_name, .. }
            | AgentSignal::Contradiction { agent_name, .. }
            | AgentSignal::BudgetExceeded { agent_name, .. } => Some(agent_name),
            AgentSignal::Shutdown | AgentSignal::From { .. } => None,
        }
    }

    /// The failure kind this signal names, as traces spell it (#679). `None`
    /// for a signal with no subject: shutdown, or a nested wrapper.
    pub fn failure_kind(&self) -> Option<&'static str> {
        Some(match self {
            AgentSignal::Timeout { .. } => "timeout",
            AgentSignal::Stuck { .. } => "stuck",
            AgentSignal::Hallucination { .. } => "hallucination",
            AgentSignal::Contradiction { .. } => "contradiction",
            AgentSignal::BudgetExceeded { .. } => "budget",
            AgentSignal::Crash { .. } => "crash",
            AgentSignal::Shutdown | AgentSignal::From { .. } => return None,
        })
    }
}

// ── Stuck Detector ───────────────────────────────────────────────────────────

/// The fixed line a warden `nudge` prefixes to the agent's next `reason`
/// prompt. See `docs/forge-reference.md` (Responses).
pub const NUDGE_LINE: &str =
    "[nudge] Your recent turns repeated the same input and answer; try a different way.";

#[derive(Debug, Clone)]
pub struct TurnRecord {
    pub response_text: String,
    /// `None` is unknown and does not count for the confidence checks.
    pub confidence: Option<f32>,
    pub memory_hash: u64,
    /// Hash of the event name and field values the turn handled.
    pub input_hash: u64,
}

/// Hash of what a dispatch handled: the event name and its field values, in
/// sorted-key order as serialised, without confidence at any depth. FNV-1a, so
/// the same input hashes the same within a run without process-random state.
/// A timer or schedule handler with no field values therefore hashes as the
/// same input on every tick of that timer.
pub fn input_hash(event: &str, params: &HashMap<String, ConfidentValue>) -> u64 {
    fn bare(value: &ConfidentValue) -> ConfidentValue {
        ConfidentValue::deterministic(match &value.value {
            Value::List(items) => Value::List(items.iter().map(bare).collect()),
            Value::Array(items) => Value::Array(items.iter().map(bare).collect()),
            Value::Record(fields) => {
                Value::Record(fields.iter().map(|(k, v)| (k.clone(), bare(v))).collect())
            }
            other => other.clone(),
        })
    }
    let values: BTreeMap<&str, ConfidentValue> = params
        .iter()
        .map(|(key, value)| (key.as_str(), bare(value)))
        .collect();
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    };
    mix(event.as_bytes());
    mix(serde_json::to_string(&values)
        .expect("serialised parameter values are valid JSON")
        .as_bytes());
    hash
}

/// Tracks last N turns to detect stuck loops.
#[derive(Debug, Clone)]
pub struct StuckDetector {
    history: Vec<TurnRecord>,
    threshold: usize,
}

impl StuckDetector {
    pub fn new(threshold: usize) -> Self {
        Self {
            history: Vec::new(),
            threshold,
        }
    }

    pub fn record_turn(&mut self, record: TurnRecord) {
        self.history.push(record);
        if self.history.len() > self.threshold * 2 {
            self.history
                .drain(..self.history.len() - self.threshold * 2);
        }
    }

    /// Returns true if the agent appears stuck.
    /// Stuck = last N turns have high similarity OR low confidence OR unchanged
    /// memory. Similarity and unchanged memory count only when every turn in
    /// the window handled the same input (same event, same field values);
    /// different events with alike answers are work, not a loop. The
    /// confidence checks do not depend on the input.
    pub fn is_stuck(&self) -> bool {
        if self.history.len() < self.threshold {
            return false;
        }
        let recent = &self.history[self.history.len() - self.threshold..];
        let same_input = recent
            .windows(2)
            .all(|pair| pair[0].input_hash == pair[1].input_hash);

        // Check 1: all responses highly similar (Jaccard > 0.8)
        let all_similar = same_input
            && recent.windows(2).all(|pair| {
                jaccard_similarity(&pair[0].response_text, &pair[1].response_text) > 0.8
            });

        // Check 2: average confidence below 0.5 — only over a full window
        // of known values; unknown turns do not count (#814).
        let avg_conf =
            recent.iter().filter_map(|t| t.confidence).sum::<f32>() / recent.len() as f32;
        let low_confidence =
            !recent.is_empty() && recent.iter().all(|t| t.confidence.is_some()) && avg_conf < 0.5;

        // Check 3: memory unchanged across all recent turns
        let memory_unchanged = same_input
            && recent
                .windows(2)
                .all(|pair| pair[0].memory_hash == pair[1].memory_hash);

        all_similar || low_confidence || (memory_unchanged && self.history.len() >= self.threshold)
    }

    /// Returns true if recent responses indicate hallucination.
    /// Hallucination = last N turns ALL have very low confidence (< 0.3).
    pub fn is_hallucinating(&self) -> bool {
        if self.history.len() < self.threshold {
            return false;
        }
        let recent = &self.history[self.history.len() - self.threshold..];
        // A full window of known values only; an unknown turn defeats the
        // check. The empty window (threshold 0) is the base behaviour.
        recent
            .iter()
            .all(|t| matches!(t.confidence, Some(c) if c < 0.3))
    }

    pub fn clear(&mut self) {
        self.history.clear();
    }
}

/// Jaccard similarity on word tokens.
pub(crate) fn jaccard_similarity(a: &str, b: &str) -> f64 {
    use std::collections::HashSet;
    let set_a: HashSet<&str> = a.split_whitespace().collect();
    let set_b: HashSet<&str> = b.split_whitespace().collect();
    if set_a.is_empty() && set_b.is_empty() {
        return 1.0;
    }
    let intersection = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
    if union == 0 {
        1.0
    } else {
        intersection as f64 / union as f64
    }
}

// ── Agent Context ────────────────────────────────────────────────────────────

/// Runtime context for an agent, shared with the executor via `Arc<Mutex<_>>`.
#[derive(Debug, Clone)]
pub struct AgentContext {
    pub memory: AgentMemory,
    pub knowledge_store: Option<SharedKnowledgeStore>,
    pub state_machine: Option<StateMachine>,
    pub timer_manager: TimerManager,
    pub event_sink: EventSink,
    pub stuck_detector: StuckDetector,
    /// A warden `nudge` is waiting for the next `reason` prompt. A flag, not
    /// a queue: repeated nudges do not pile up, and an unconsumed hint does
    /// no harm.
    pub pending_nudge: bool,
    /// Number of nudges this instance has received. Signals sent before a
    /// nudge carry the older number and are dropped after it.
    pub nudges: u64,
}

impl AgentContext {
    pub fn new(
        memory: AgentMemory,
        knowledge_store: Option<SharedKnowledgeStore>,
        state_machine: Option<StateMachine>,
        timer_manager: TimerManager,
        stuck_threshold: usize,
    ) -> Self {
        Self {
            memory,
            knowledge_store,
            state_machine,
            timer_manager,
            event_sink: EventSink::new(),
            stuck_detector: StuckDetector::new(stuck_threshold),
            pending_nudge: false,
            nudges: 0,
        }
    }

    /// Record a warden `nudge`: the next `reason` prompt carries the hint,
    /// and the turn history starts from zero so the next report needs a
    /// full window again.
    pub fn nudge(&mut self) {
        self.pending_nudge = true;
        self.nudges += 1;
        self.stuck_detector.clear();
    }

    /// Take a waiting hint, leaving none behind.
    pub fn take_nudge(&mut self) -> bool {
        std::mem::take(&mut self.pending_nudge)
    }
}

// ── Shared-state identity (#601) ─────────────────────────────────────────────

fn storage_error(key: &str, err: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Storage {
        key: key.to_string(),
        message: err.to_string(),
    }
}

/// Storage error for saved agent state that cannot be restored (#854). It says
/// "move", not "delete": the file holds the state of every agent.
fn restore_error(key: &str, path: &Path, reason: impl std::fmt::Display) -> RuntimeError {
    let server_note = if path.file_name().is_some_and(|name| name == "server.redb") {
        "; it also holds other data of the server"
    } else {
        ""
    };
    storage_error(
        key,
        format!(
            "{reason}; correct the program (for example a renamed state), or move the storage file '{}' out of the storage root to start without saved state; that file holds the state of every agent using it{server_note}",
            path.display()
        ),
    )
}

/// True when two live instances of this declaration would share stored state:
/// it declares memory or a lifecycle, or stored state already exists under its
/// declaration name.
pub fn declaration_has_shared_state(
    storage: &crate::runtime::storage::SharedStorage,
    decl: &AgentDecl,
) -> Result<bool, RuntimeError> {
    if !decl.memory.is_empty() || decl.lifecycle.is_some() {
        return Ok(true);
    }
    let memory_key = format!("agent:{}:memory", decl.name.node);
    if storage
        .get(&memory_key)
        .map_err(|e| storage_error(&memory_key, e))?
        .is_some()
    {
        return Ok(true);
    }
    let lifecycle_key = format!("agent:{}:lifecycle", decl.name.node);
    Ok(storage
        .get(&lifecycle_key)
        .map_err(|e| storage_error(&lifecycle_key, e))?
        .is_some())
}

/// Validate stored agent state before a run starts spawning (#601). A corrupt
/// value must fail naming its key rather than silently starting fresh.
pub fn validate_stored_agent_state(
    storage: &crate::runtime::storage::SharedStorage,
    decl: &AgentDecl,
    states: Option<&StatesDecl>,
) -> Result<(), RuntimeError> {
    let memory_key = format!("agent:{}:memory", decl.name.node);
    match storage.get(&memory_key) {
        Ok(Some(json)) => {
            serde_json::from_str::<HashMap<String, ConfidentValue>>(&json)
                .map_err(|e| restore_error(&memory_key, storage.path(), e))?;
        }
        Ok(None) => {}
        Err(e) => return Err(restore_error(&memory_key, storage.path(), e)),
    }
    if let Some(states_decl) = states {
        let lifecycle_key = format!("agent:{}:lifecycle", decl.name.node);
        match storage.get(&lifecycle_key) {
            Ok(Some(saved)) => {
                let state_machine = StateMachine::new(states_decl);
                if !state_machine.graph.contains_key(&saved) {
                    return Err(restore_error(
                        &lifecycle_key,
                        storage.path(),
                        format!("unknown lifecycle state '{}'", saved),
                    ));
                }
            }
            Ok(None) => {}
            Err(e) => return Err(restore_error(&lifecycle_key, storage.path(), e)),
        }
    }
    Ok(())
}

/// RAII claim for one live instance of a declaration in shared storage.
pub struct LiveStateClaim {
    storage: crate::runtime::storage::SharedStorage,
    declaration: String,
}

impl LiveStateClaim {
    pub fn acquire(
        storage: crate::runtime::storage::SharedStorage,
        declaration: &str,
    ) -> Option<Self> {
        if storage.claim_live_declaration(declaration) {
            Some(Self {
                storage,
                declaration: declaration.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for LiveStateClaim {
    fn drop(&mut self) {
        self.storage.release_live_declaration(&self.declaration);
    }
}

pub(crate) fn restored_memory_keys(json: &str, declared: &[Spanned<FieldDef>]) -> Vec<String> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let declared_names: HashSet<&str> = declared.iter().map(|fd| fd.node.name.as_str()).collect();
    let mut keys: Vec<String> = map
        .keys()
        .filter(|k| declared_names.contains(k.as_str()))
        .cloned()
        .collect();
    keys.sort();
    keys
}

// ── Agent Process ────────────────────────────────────────────────────────────

/// Errors from a supervised `if stuck` recovery body that keep their own type
/// instead of becoming `StuckRecoveryFailed` (#692).
fn stuck_recovery_error_passthrough(err: &RuntimeError) -> bool {
    matches!(
        err,
        RuntimeError::Storage { .. }
            | RuntimeError::DuplicateAgentState { .. }
            | RuntimeError::BudgetExceeded { .. }
            | RuntimeError::InboxOverflow { .. }
            | RuntimeError::RetryLimitExceeded { .. }
            | RuntimeError::Exit(_)
    )
}

/// Owns an agent's inbox receiver and traces events still queued when the
/// receiver is dropped — whether by `shutdown`, a panic or a task abort (#768).
struct InboxGuard {
    inbox: Option<mpsc::Receiver<EventPayload>>,
    tracer: Option<Tracer>,
    agent: String,
}

impl InboxGuard {
    fn new(inbox: mpsc::Receiver<EventPayload>, tracer: Option<Tracer>, agent: String) -> Self {
        Self {
            inbox: Some(inbox),
            tracer,
            agent,
        }
    }

    async fn recv(&mut self) -> Option<EventPayload> {
        match self.inbox.as_mut() {
            Some(inbox) => inbox.recv().await,
            None => None,
        }
    }

    fn close(&mut self) {
        if let Some(ref mut inbox) = self.inbox {
            inbox.close();
        }
    }
}

impl Drop for InboxGuard {
    fn drop(&mut self) {
        let Some(mut inbox) = self.inbox.take() else {
            return;
        };
        inbox.close();
        if let Some(t) = &self.tracer {
            while let Ok(payload) = inbox.try_recv() {
                t.event_delivery_failed(&payload.event_name, &self.agent, "agent ended");
            }
        }
    }
}

/// Runtime agent process: holds declaration, context, and executor.
pub struct AgentProcess {
    pub decl: AgentDecl,
    context: Arc<Mutex<AgentContext>>,
    executor: TaskExecutor,
    event_bus: Option<SharedEventBus>,
    /// Shared with this process's registry entry: stopping before shutdown
    /// closes the inbox, ended when the process drops (#768).
    process_state: SharedProcessState,
    /// Identity this process owns from construction (#677).
    identity: AgentIdentity,
    /// Subscribe on the bus under the identity's instance id, so stopping one
    /// instance of a declaration leaves other instances subscribed (#576).
    /// `false` for a process no supervisor registered (#680).
    bus_token: bool,
    /// One ordered inbox per agent (#575): every subscription — declared,
    /// schedule, correlate — delivers into this receiver, in publish order.
    /// Dropped on shutdown so the bus can forget the agent (#576).
    event_inbox: Option<InboxGuard>,
    /// Per-agent event inbox capacity (#607), from `[system] inbox_capacity`.
    inbox_capacity: usize,
    /// Declared filters per event name, in declaration order. A published
    /// event is dispatched once when the list holds an unfiltered entry or
    /// any filter accepts it.
    event_filters: HashMap<String, Vec<Option<Spanned<Expr>>>>,
    timer_engine: Arc<Mutex<TimerEngine>>,
    pub timer_rx: mpsc::Receiver<TimerFired>,
    warden_tx: Option<mpsc::Sender<AgentSignal>>,
    storage: Option<crate::runtime::storage::SharedStorage>,
    /// Parent's `say` output buffer to share, when spawned inline from
    /// `fn main` (#437) — makes the parent's `outputs()` see child output.
    shared_output: Option<Arc<Mutex<Vec<String>>>>,
    /// System start gate (#545): `run()` holds `on start` until this flips to
    /// `true`, so no start handler can publish before every agent subscribed.
    /// `None` — a standalone or runtime-spawned agent — never waits.
    start_gate: Option<tokio::sync::watch::Receiver<bool>>,
    /// Storage read/parse failure recorded at construction (#601); `run()`
    /// returns it, and direct dispatch refuses with it (#854) instead of
    /// silently starting fresh.
    startup_error: Option<RuntimeError>,
    /// Knowledge-store open failure. Direct dispatch (`forge send`, `forge
    /// agent`, pool workers, built binaries) rejects it (#614); saved-state
    /// errors are refused the same way (#854).
    knowledge_error: Option<RuntimeError>,
    /// Memory keys and lifecycle state restored from storage at construction
    /// (#601); `run()` traces them immediately before `AgentStarted` so a
    /// refused spawn leaves no restore event or summary row.
    restored_memory_keys: Vec<String>,
    restored_lifecycle: Option<String>,
    /// Live identity held in shared storage while this agent is alive (#601).
    live_claim: Option<LiveStateClaim>,
    /// Run owner that tracks blocking cleanup work for this agent (#613, #637).
    run_owner: Option<RunOwner>,
    /// True once this process was committed to a run task (#590, #637).
    armed_for_run: bool,
    /// True once `shutdown()` traced this process's orderly shutdown.
    shutdown_traced: bool,
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        // Dropping the guard closes the inbox and traces queued events.
        drop(self.event_inbox.take());
        self.cleanup_resources();
        if self.armed_for_run && !self.shutdown_traced {
            let reason = if std::thread::panicking() {
                "panic"
            } else {
                "aborted"
            };
            if let Some(t) = self.executor.tracer() {
                t.agent_shutdown(&self.decl.name.node, reason);
            }
        }
        // Release the live-state claim before the ended state becomes visible
        // so a replacement can take it without a duplicate-state error (#768).
        self.live_claim = None;
        self.process_state.mark_ended();
    }
}

impl AgentProcess {
    /// Create a new agent process from its declaration.
    ///
    /// If `shared_knowledge_store` is provided, the agent uses that instance
    /// instead of opening the store it declares. Tests may inject a store;
    /// the runtime passes `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        decl: AgentDecl,
        states: Option<&StatesDecl>,
        registry: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        program: Program,
        storage: Option<crate::runtime::storage::SharedStorage>,
        instance_registry: Option<crate::runtime::instance_registry::SharedInstanceRegistry>,
        shared_knowledge_store: Option<SharedKnowledgeStore>,
    ) -> Self {
        Self::new_with_identity(
            AgentIdentity::new(&decl.name.node),
            decl,
            states,
            registry,
            tracer,
            program,
            storage,
            instance_registry,
            shared_knowledge_store,
        )
    }

    /// Create a new agent process with a caller-supplied identity.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_identity(
        identity: AgentIdentity,
        decl: AgentDecl,
        states: Option<&StatesDecl>,
        registry: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        program: Program,
        storage: Option<crate::runtime::storage::SharedStorage>,
        instance_registry: Option<crate::runtime::instance_registry::SharedInstanceRegistry>,
        shared_knowledge_store: Option<SharedKnowledgeStore>,
    ) -> Self {
        let tracer = tracer.map(|t| t.scoped(identity.clone()));
        let mut startup_error: Option<RuntimeError> = None;
        let mut knowledge_error: Option<RuntimeError> = None;
        let mut memory_restored_keys: Vec<String> = Vec::new();
        let mut lifecycle_restored: Option<String> = None;
        let mut memory = AgentMemory::new(&decl.memory);

        // Load memory from storage if available (#57/#601). A storage failure
        // is recorded and surfaced by `run()`, not swallowed.
        if let Some(ref store) = storage {
            let key = format!("agent:{}:memory", decl.name.node);
            match store.get(&key) {
                Ok(Some(json)) => match memory.restore_from_json(&json) {
                    Ok(()) => {
                        memory_restored_keys = restored_memory_keys(&json, &decl.memory);
                    }
                    Err(e) => {
                        let err = restore_error(&key, store.path(), e);
                        if let Some(t) = tracer.as_ref() {
                            t.storage_error(&decl.name.node, &key, &err.to_string());
                        }
                        startup_error = Some(err);
                    }
                },
                Ok(None) => {}
                Err(e) => {
                    let err = restore_error(&key, store.path(), e);
                    if let Some(t) = tracer.as_ref() {
                        t.storage_error(&decl.name.node, &key, &err.to_string());
                    }
                    startup_error = Some(err);
                }
            }
        }
        let state_machine = states.map(|s| {
            let mut sm = StateMachine::new(s);
            if let Some(ref store) = storage {
                let key = format!("agent:{}:lifecycle", decl.name.node);
                match store.get(&key) {
                    Ok(Some(saved_state)) => {
                        if sm.graph.contains_key(&saved_state) {
                            sm.set_current(&saved_state);
                            lifecycle_restored = Some(saved_state);
                        } else if startup_error.is_none() {
                            let err = restore_error(
                                &key,
                                store.path(),
                                format!("unknown lifecycle state '{}'", saved_state),
                            );
                            if let Some(t) = tracer.as_ref() {
                                t.storage_error(&decl.name.node, &key, &err.to_string());
                            }
                            startup_error = Some(err);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if startup_error.is_none() {
                            let err = restore_error(&key, store.path(), e);
                            if let Some(t) = tracer.as_ref() {
                                t.storage_error(&decl.name.node, &key, &err.to_string());
                            }
                            startup_error = Some(err);
                        }
                    }
                }
            }
            sm
        });
        let timer_manager = TimerManager::new(&decl.timers);
        let stuck_threshold = decl
            .stuck_policy
            .as_ref()
            .and_then(|sp| sp.node.turns)
            .unwrap_or(3) as usize;

        // Use an injected store if provided; otherwise open the declared store.
        // The process-wide registry makes every agent that resolves to the same
        // store file share one live instance (#716, #711).
        let knowledge_store: Option<SharedKnowledgeStore> =
            if let Some(shared) = shared_knowledge_store {
                Some(shared)
            } else if let Some(kd) = decl.knowledge.as_ref() {
                let (store_path, _) = resolve_store_config(&kd.node);
                match KnowledgeStore::open_declared(&kd.node) {
                    Ok(store) => Some(store),
                    Err(err) => {
                        knowledge_error = Some(err.clone());
                        if startup_error.is_none() {
                            let key = match &err {
                                RuntimeError::Storage { key, .. } => key.clone(),
                                _ => store_path.clone(),
                            };
                            if let Some(t) = tracer.as_ref() {
                                t.storage_error(&decl.name.node, &key, &err.to_string());
                            }
                            startup_error = Some(err);
                        }
                        None
                    }
                }
            } else {
                None
            };

        let context = Arc::new(Mutex::new(AgentContext::new(
            memory,
            knowledge_store,
            state_machine,
            timer_manager,
            stuck_threshold,
        )));

        // Async timer engine (issue #20)
        let (fire_tx, timer_rx) = mpsc::channel::<TimerFired>(64);
        let timer_engine = Arc::new(Mutex::new(TimerEngine::new(
            &decl.name.node,
            &decl.timers,
            fire_tx,
            tracer.clone(),
        )));

        let cmd_mgr = Arc::new(Mutex::new(
            crate::runtime::command_manager::CommandManager::new(),
        ));
        let instance_registry = instance_registry
            .unwrap_or_else(|| Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new())));
        let mut executor = TaskExecutor::new(program, registry, tracer)
            .with_identity(identity.clone())
            .with_agent_context(context.clone())
            .with_timer_engine(timer_engine.clone())
            .with_command_manager(cmd_mgr)
            .with_instance_registry(instance_registry);

        // Wire storage for data.store/data.get operations (#140)
        if let Some(ref store) = storage {
            executor = executor.with_storage(store.clone());
        }

        // Wire persistent memory storage into executor (issue #57)
        if decl.memory_persistent {
            if let Some(ref store) = storage {
                executor = executor.with_persistent_memory(store.clone(), decl.name.node.clone());
            }
        }

        Self {
            decl,
            context,
            executor,
            event_bus: None,
            process_state: SharedProcessState::running(),
            identity,
            bus_token: false,
            event_inbox: None,
            inbox_capacity: crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY,
            event_filters: HashMap::new(),
            timer_engine,
            timer_rx,
            warden_tx: None,
            storage,
            shared_output: None,
            start_gate: None,
            startup_error,
            knowledge_error,
            restored_memory_keys: memory_restored_keys,
            restored_lifecycle: lifecycle_restored,
            live_claim: None,
            run_owner: None,
            armed_for_run: false,
            shutdown_traced: false,
        }
        .with_run_owner(RunOwner::new())
    }

    /// Take a storage restore error recorded at construction (#601) so a spawn
    /// site can reject before spawning.
    pub fn take_startup_error(&mut self) -> Option<RuntimeError> {
        self.startup_error.take()
    }

    /// The `memory persistent` keys restored from storage when the process was
    /// built, in sorted order.
    pub fn restored_memory_keys(&self) -> &[String] {
        &self.restored_memory_keys
    }

    /// Set the capacity of this agent's single event inbox (#607) and of the
    /// executor it carries, so agents and pools it spawns inherit it.
    pub fn with_inbox_capacity(mut self, capacity: usize) -> Self {
        self.inbox_capacity = capacity;
        self.executor = self.executor.clone().with_inbox_capacity(capacity);
        self
    }

    /// The identity this process owns from construction (#677).
    pub fn identity(&self) -> &AgentIdentity {
        &self.identity
    }

    /// The shared state its registry entry holds (#768).
    pub fn process_state(&self) -> SharedProcessState {
        self.process_state.clone()
    }

    /// Tag a signal this process sends about itself with its own instance, so
    /// the warden can drop it once this instance has been replaced (#679),
    /// and with the number of nudges its context had when the report arose.
    fn self_signal(&self, nudges: u64, signal: AgentSignal) -> AgentSignal {
        AgentSignal::From {
            origin: self.identity.instance_id,
            nudges,
            signal: Box::new(signal),
        }
    }

    /// Send the warden this dispatch's stuck signals, `Hallucination` before
    /// `Stuck` (#679). A supervised recovery calls this only after its body
    /// succeeds (#692).
    fn send_stuck_signals(&self, nudges: u64, is_stuck: bool, is_hallucinating: bool, event: &str) {
        let Some(ref tx) = self.warden_tx else {
            return;
        };
        if is_hallucinating {
            let _ = tx.try_send(self.self_signal(
                nudges,
                AgentSignal::Hallucination {
                    agent_name: self.decl.name.node.clone(),
                    detail: format!("repeated low confidence responses in handler '{}'", event),
                },
            ));
        }
        if is_stuck {
            let _ = tx.try_send(self.self_signal(
                nudges,
                AgentSignal::Stuck {
                    agent_name: self.decl.name.node.clone(),
                },
            ));
        }
    }

    /// Attach an already-acquired live identity claim (#601).
    pub fn with_live_claim(mut self, claim: LiveStateClaim) -> Self {
        self.live_claim = Some(claim);
        self
    }

    fn storage_failure(&self, key: &str, err: impl std::fmt::Display) -> RuntimeError {
        let err = storage_error(key, err);
        if let Some(t) = self.executor.tracer() {
            t.storage_error(&self.decl.name.node, key, &err.to_string());
        }
        err
    }

    /// Persist memory (with correlation rows) and lifecycle state after a
    /// handler completes or the agent retires (#57/#601).
    fn persist_state(&self) -> Result<(), RuntimeError> {
        let ctx = self.context.lock().unwrap();
        let Some(store) = self.storage.as_ref() else {
            return Ok(());
        };
        let key = format!("agent:{}:memory", self.decl.name.node);
        let json = ctx
            .memory
            .to_json()
            .map_err(|e| self.storage_failure(&key, e))?;
        // Collect correlation upserts atomically with the memory blob so
        // external events can never route into a session whose memory isn't
        // yet on disk (issue #334).
        let mut correlation_rows: Vec<(String, String, String, String)> =
            Vec::with_capacity(self.decl.correlates.len());
        for correlate_sp in &self.decl.correlates {
            let field = correlate_sp.node.field_name.node.as_str();
            if let Some(cv) = ctx.memory.get(field) {
                if let Value::Text(s) = &cv.value {
                    if !s.is_empty() {
                        correlation_rows.push((
                            self.decl.name.node.clone(),
                            field.to_string(),
                            s.clone(),
                            self.decl.name.node.clone(),
                        ));
                    }
                }
            }
        }
        let lifecycle = ctx.state_machine.as_ref().map(|sm| {
            (
                format!("agent:{}:lifecycle", self.decl.name.node),
                sm.current.clone(),
            )
        });
        store
            .store_memory_with_correlations(
                &key,
                &json,
                &correlation_rows,
                lifecycle.as_ref().map(|(k, v)| (k.as_str(), v.as_str())),
            )
            .map_err(|e| self.storage_failure(&key, e))?;
        if !correlation_rows.is_empty() {
            if let Some(t) = self.executor.tracer() {
                for (agent, field, value, target) in &correlation_rows {
                    t.correlation_registered(agent, field, value, target);
                }
            }
        }
        Ok(())
    }

    /// Share the spawning parent's `say` output buffer (#437).
    ///
    /// Used by `Stmt::Spawn` when spawning inline from `fn main` so that
    /// `TaskExecutor::outputs()` on the parent reflects child `say` output —
    /// letting `forge run` warn when a whole program produced nothing
    /// observable.
    pub fn with_shared_output(mut self, output: Arc<Mutex<Vec<String>>>) -> Self {
        self.shared_output = Some(output.clone());
        self.executor = self.executor.clone().with_shared_output(output);
        self
    }

    /// Inherit the spawning parent's `say` echo setting (#475) so a child
    /// agent never writes to stdout under `forge run --json`.
    pub fn with_stdout_echo(mut self, echo: bool) -> Self {
        self.executor = self.executor.clone().with_stdout_echo(echo);
        self
    }

    /// Inherit the spawning parent's run cost tracker (#475).
    pub fn with_cost_tracker_opt(
        mut self,
        tracker: Option<crate::llm::cost_tracker::CostTracker>,
    ) -> Self {
        self.executor = self.executor.clone().with_cost_tracker_opt(tracker);
        self
    }

    /// Set working directory for sandbox isolation (issue #194).
    pub fn with_working_dir(mut self, dir: impl Into<crate::runtime::sandbox::WorkDir>) -> Self {
        self.executor = self.executor.clone().with_working_dir(dir);
        self
    }

    /// Attach a skill executor for LLM-mediated skill bridge (#276).
    pub fn with_skill_executor(
        mut self,
        skill_exec: std::sync::Arc<crate::runtime::skill_executor::SkillExecutor>,
    ) -> Self {
        self.executor = self.executor.clone().with_skill_executor(skill_exec);
        self
    }

    /// Attach the run owner that tracks blocking cleanup tasks (#613, #637).
    pub fn with_run_owner(mut self, owner: RunOwner) -> Self {
        self.timer_engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_owner(owner.clone());
        if let Some(mgr) = self.executor.command_manager() {
            mgr.lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_owner(owner.clone());
        }
        self.executor = self.executor.clone().with_run_owner(owner.clone());
        self.run_owner = Some(owner);
        self
    }

    /// Attach source text for runtime call-site locations (#821).
    pub fn with_source(mut self, source: impl Into<Arc<str>>) -> Self {
        self.executor = self.executor.clone().with_source(source);
        self
    }

    /// Attach several source files for runtime call-site locations (#821).
    pub fn with_sources(mut self, sources: &[(&str, &str)]) -> Self {
        self.executor = self.executor.clone().with_sources(sources);
        self
    }

    /// Hand a [`SourceFiles`] value on unchanged (#821).
    pub(crate) fn with_source_files(mut self, sources: Option<SourceFiles>) -> Self {
        self.executor = self.executor.clone().with_source_files(sources);
        self
    }

    /// Mark this process as committed to a run task so an abort or panic
    /// traces one `AgentShutdown` from `Drop` (#590, #637).
    pub fn arm_for_run(&mut self) {
        self.armed_for_run = true;
    }

    /// Get a reference to the shared context.
    pub fn context(&self) -> &Arc<Mutex<AgentContext>> {
        &self.context
    }

    /// The `say` lines this agent produced, in order (#475). Shares the
    /// spawning parent's buffer when `with_shared_output` was used.
    pub fn outputs(&self) -> Vec<String> {
        self.executor.outputs()
    }

    /// A stop target for this agent; stopping it does not drop the process
    /// (#643), so `outputs()` and the cost tracker stay readable.
    pub fn stop_handle(&self) -> ProgramStop {
        self.executor.stop_handle_without_system()
    }

    /// Attach a warden signal channel for reporting stuck status.
    /// Also wires the signal into the session manager for contradiction
    /// reporting (issue #205).
    pub fn with_warden_signal(mut self, tx: mpsc::Sender<AgentSignal>) -> Self {
        // Wire warden signal into the session manager so contradictions
        // detected during verification can reach the warden.
        self.executor.set_session_warden_signal(tx.clone());
        self.warden_tx = Some(tx);
        self
    }

    /// Attach the run's session manager to this process (#692).
    pub fn with_session_manager(
        mut self,
        mgr: crate::runtime::session_manager::SharedSessionManager,
    ) -> Self {
        self.executor = self.executor.clone().with_session_manager(mgr);
        self
    }

    /// Dispatch an event to the appropriate handler.
    pub async fn dispatch(
        &self,
        event: &str,
        params: HashMap<String, ConfidentValue>,
    ) -> Result<Option<ConfidentValue>, RuntimeError> {
        // Each handler starts a fresh call chain (#821).
        self.executor.reset_call_depth();
        // A damaged knowledge store or saved state blocks every handler,
        // including direct dispatch callers (`forge send`, `forge agent`,
        // generated agent commands) that never go through `run()`. Do not
        // consume the error: repeated dispatches must fail the same way.
        if let Some(err) = self.knowledge_error.clone() {
            return Err(err);
        }
        if let Some(err) = self.startup_error.clone() {
            return Err(err);
        }
        // Find matching handler
        let handler = self
            .decl
            .handlers
            .iter()
            .find(|h| h.node.event.node == event)
            .ok_or_else(|| {
                RuntimeError::Unsupported(format!("no handler for event '{}'", event))
            })?;

        // Build environment with handler params and memory
        let mut env = Env::new();
        for (name, val) in &params {
            env.bind(name, val.clone());
        }
        // Bind handler declared params from positional args
        for param in &handler.node.params {
            if let Some(val) = params.get(&param.node.name) {
                env.bind(&param.node.name, val.clone());
            }
        }
        // Bind memory as a record and lifecycle as current state name
        {
            let ctx = self.context.lock().unwrap();
            env.bind("memory", ctx.memory.to_record());
            if let Some(ref sm) = ctx.state_machine {
                env.bind(
                    "lifecycle",
                    ConfidentValue::deterministic(Value::Text(sm.current.clone())),
                );
                // Bind state names as self-referencing strings so
                // `requires lifecycle == waiting` works as expected
                for state_name in sm.graph.keys() {
                    env.bind(
                        state_name,
                        ConfidentValue::deterministic(Value::Text(state_name.clone())),
                    );
                }
            }
        }

        // Evaluate requires guards
        for req in &handler.node.requires {
            let cond_val = self
                .executor
                .eval_expr(&req.node.condition, &mut env)
                .await?;
            if !truthy(&cond_val) {
                if let Some(t) = self.executor.tracer() {
                    t.handler_completed(
                        &self.decl.name.node,
                        event,
                        "blocked_by_requires",
                        0,
                        None,
                    );
                }
                return self.apply_fail_policy(&req.node.on_fail, &mut env).await;
            }
        }

        // Emit HandlerStarted after requires pass (issue #255)
        if let Some(t) = self.executor.tracer() {
            t.handler_started(&self.decl.name.node, event);
        }
        let handler_started_at = std::time::Instant::now();

        // Execute handler body with timeout detection.
        // The historical 60s cap kills long LLM `reason`/`web` generations on
        // slow local servers (e.g. the newspaper editor agent) — overridable
        // via FORGE_HANDLER_TIMEOUT_SECS (default unchanged for compat).
        let handler_timeout = std::env::var("FORGE_HANDLER_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_secs)
            .unwrap_or_else(|| std::time::Duration::from_secs(60));
        let exec_future = self.executor.exec_stmts(&handler.node.body, &mut env);
        let result = match tokio::time::timeout(handler_timeout, exec_future).await {
            Ok(Ok(_)) => None,
            Ok(Err(RuntimeError::GiveSignal(val, ..))) => Some(val),
            Ok(Err(e)) => {
                // Retirement and `proc.exit` are handler outcomes that must
                // checkpoint the transition/memory they made before the agent
                // exits (#601, #747).
                let outcome_status = match &e {
                    RuntimeError::RetireSignal => Some("success"),
                    RuntimeError::Exit(_) => Some("exit"),
                    _ => None,
                };
                if let Some(status) = outcome_status {
                    if let Err(pe) = self.persist_state() {
                        if let Some(t) = self.executor.tracer() {
                            t.handler_completed(
                                &self.decl.name.node,
                                event,
                                "error",
                                handler_started_at.elapsed().as_millis() as u64,
                                None,
                            );
                        }
                        return Err(pe);
                    }
                    if let Some(t) = self.executor.tracer() {
                        t.handler_completed(
                            &self.decl.name.node,
                            event,
                            status,
                            handler_started_at.elapsed().as_millis() as u64,
                            None,
                        );
                    }
                    return Err(e);
                }
                if let Some(t) = self.executor.tracer() {
                    t.handler_completed(
                        &self.decl.name.node,
                        event,
                        "error",
                        handler_started_at.elapsed().as_millis() as u64,
                        None,
                    );
                }
                return Err(e);
            }
            Err(_elapsed) => {
                // Handler timed out — signal warden
                if let Some(ref tx) = self.warden_tx {
                    // Before the signal: the warden must not nudge it now.
                    self.process_state.mark_stopping();
                    let _ = tx.try_send(self.self_signal(
                        0,
                        AgentSignal::Timeout {
                            agent_name: self.decl.name.node.clone(),
                        },
                    ));
                }
                if let Some(t) = self.executor.tracer() {
                    t.handler_completed(
                        &self.decl.name.node,
                        event,
                        "timeout",
                        handler_started_at.elapsed().as_millis() as u64,
                        None,
                    );
                }
                // Typed so the supervisor can classify this failure as
                // `Timeout` if it sees the exit before the queued signal
                // (#679).
                return Err(RuntimeError::HandlerTimeout {
                    agent: self.decl.name.node.clone(),
                    handler: event.to_string(),
                    seconds: handler_timeout.as_secs(),
                });
            }
        };

        // Emit HandlerCompleted for success path (issue #255)
        if let Some(t) = self.executor.tracer() {
            let confidence = result.as_ref().and_then(|v| v.confidence);
            t.handler_completed(
                &self.decl.name.node,
                event,
                "success",
                handler_started_at.elapsed().as_millis() as u64,
                confidence,
            );
        }

        // Record turn for stuck detection — only handlers that actually
        // produced a response (hit a `give` clause) are meaningful signal.
        // Event-absorption handlers that return Unit would otherwise feed
        // identical empty response_texts to StuckDetector and trivially
        // satisfy the Jaccard "all similar" check, tripping the warden
        // after a handful of bounded side-effect dispatches. See #286.
        if let Some(ref v) = result {
            let response_text = format!("{}", v.value);
            let confidence = v.confidence;
            let mut ctx = self.context.lock().unwrap();
            let memory_hash = ctx.memory.snapshot_hash();
            ctx.stuck_detector.record_turn(TurnRecord {
                response_text,
                confidence,
                memory_hash,
                input_hash: input_hash(event, &params),
            });
        }

        // Persist memory and lifecycle state after handler execution.
        // Ensures both survive across CLI invocations (forge send / binary/run).
        self.persist_state()?;

        // Check stuck detection and execute stuck policy if needed. One
        // dispatch can satisfy both detectors at once; Hallucination is sent
        // first, then Stuck. Under a warden with a declared `if stuck` policy
        // the local recovery body runs first and the warden is told only after
        // it succeeds (#692): the supervisor's origin check can then drop the
        // second signal if the first replaced the instance (#679).
        // The nudges are read with the history they belong to: one that comes
        // during the recovery answers this report.
        let (nudges, is_stuck, is_hallucinating) = {
            let ctx = self.context.lock().unwrap();
            (
                ctx.nudges,
                ctx.stuck_detector.is_stuck(),
                ctx.stuck_detector.is_hallucinating(),
            )
        };
        let recovery_first =
            is_stuck && self.warden_tx.is_some() && self.decl.stuck_policy.is_some();
        if !recovery_first {
            self.send_stuck_signals(nudges, is_stuck, is_hallucinating, event);
        }
        if is_stuck {
            if let Some(ref policy) = self.decl.stuck_policy {
                // Re-bind memory for stuck policy body
                {
                    let ctx = self.context.lock().unwrap();
                    env.bind("memory", ctx.memory.to_record());
                }
                let outcome = if recovery_first {
                    let body = self.executor.exec_stmts(&policy.node.body, &mut env);
                    match tokio::time::timeout(handler_timeout, body).await {
                        Ok(Ok(_)) => Ok(None),
                        Ok(Err(RuntimeError::GiveSignal(val, ..))) => Ok(Some(val)),
                        Ok(Err(RuntimeError::RetireSignal)) => Err(RuntimeError::RetireSignal),
                        Ok(Err(e)) => {
                            let owner_stopped = self
                                .run_owner
                                .as_ref()
                                .is_some_and(|owner| owner.is_stopped());
                            if owner_stopped || stuck_recovery_error_passthrough(&e) {
                                Err(e)
                            } else {
                                Err(RuntimeError::StuckRecoveryFailed {
                                    agent: self.decl.name.node.clone(),
                                    detail: e.to_string(),
                                })
                            }
                        }
                        Err(_elapsed) => Err(RuntimeError::StuckRecoveryFailed {
                            agent: self.decl.name.node.clone(),
                            detail: format!(
                                "stuck recovery exceeded handler limit of {}s",
                                handler_timeout.as_secs()
                            ),
                        }),
                    }
                } else {
                    match self.executor.exec_stmts(&policy.node.body, &mut env).await {
                        Ok(_) => Ok(None),
                        Err(RuntimeError::GiveSignal(val, ..)) => Ok(Some(val)),
                        Err(e) => Err(e),
                    }
                };
                let give = match outcome {
                    Ok(None) => None,
                    Ok(Some(val)) => Some(val),
                    Err(RuntimeError::RetireSignal) => {
                        self.persist_state()?;
                        return Err(RuntimeError::RetireSignal);
                    }
                    Err(e) => return Err(e),
                };
                if recovery_first {
                    // Persist the recovery body's memory, deliver what it
                    // emitted, and only then tell the warden. A persist or
                    // delivery failure sends nothing.
                    self.persist_state()?;
                    if self.event_bus.is_some() {
                        self.drain_event_sink().await?;
                        if let Some(ref bus) = self.event_bus {
                            if let Some(err) = bus.read().await.overflow_error() {
                                return Err(err);
                            }
                        }
                    }
                    self.send_stuck_signals(nudges, is_stuck, is_hallucinating, event);
                }
                if let Some(val) = give {
                    return Ok(Some(val));
                }
            }
        }

        Ok(result)
    }

    // ── EventBus integration (issue #19) ──────────────────────────────────

    /// Hold `on start` until the system's start gate opens (#545).
    ///
    /// A `system` subscribes every agent before any `on start` runs, so an
    /// emit from a start handler cannot outrun a later binding. The gate
    /// receiver stays usable across restarts: once the flag is `true`, later
    /// `run()` calls proceed without waiting. A sender dropped before opening
    /// the gate never runs `on start`.
    pub fn with_start_gate(mut self, gate: tokio::sync::watch::Receiver<bool>) -> Self {
        self.start_gate = Some(gate);
        self
    }

    /// Subscribe this process under its identity's instance id (#680), so the
    /// identity is the single source of the bus token, the registry id and the
    /// trace id alike. Callers that register the instance with a supervisor
    /// call this before subscribing; a standalone process (`forge agent`, a
    /// generated runtime) keeps its tokenless subscription.
    pub fn with_identity_token(mut self) -> Self {
        self.bus_token = true;
        self
    }

    /// Attach an event bus and register this agent's subscriptions.
    ///
    /// Every registration — declared `subscribe`, implicit `schedule`
    /// subscription, correlate source — is grouped by event name and pointed
    /// at one agent-owned inbox channel, so a published event reaches the
    /// agent once and in publish order (#575).
    ///
    /// Each declared `schedule` also gets an implicit bus subscription on its
    /// own name — `WakeService` publishes scheduled fires as regular events,
    /// and the agent's `on <schedule_name>` handler consumes them through the
    /// same event loop that handles ordinary subscribes. This keeps the
    /// "schedules arrive as normal bus events" contract honest without
    /// forcing every agent author to write an explicit `subscribe` line
    /// alongside each `schedule` block (issue #332).
    pub async fn with_event_bus(self, bus: SharedEventBus) -> Self {
        let mut bus_guard = bus.write().await;
        self.subscribe_with_guard(&bus, &mut bus_guard)
    }

    /// Synchronous subscription body for callers already holding the bus write
    /// guard (#613, #637). Registers the same subscriptions and inbox as
    /// [`AgentProcess::with_event_bus`].
    pub fn subscribe_with_guard(mut self, bus: &SharedEventBus, bus_guard: &mut EventBus) -> Self {
        let mut filters: HashMap<String, Vec<Option<Spanned<Expr>>>> = HashMap::new();
        for sub in &self.decl.subscriptions {
            filters
                .entry(sub.node.event_name.node.clone())
                .or_default()
                .push(sub.node.filter.clone());
        }
        for schedule in &self.decl.schedules {
            // For `mode: wake`, WakeService publishes the schedule's
            // `emit:` event (or `{name}.tick` fallback) — not the
            // schedule name itself (#333). Subscribe to the actual
            // event the dispatcher will publish so the agent's handler
            // receives it.
            let event_name = match schedule.node.mode.as_ref().map(|m| m.node) {
                Some(crate::ast::ScheduleMode::Wake) => schedule
                    .node
                    .emit
                    .as_ref()
                    .map(|e| e.node.clone())
                    .unwrap_or_else(|| format!("{}.tick", schedule.node.name.node)),
                _ => schedule.node.name.node.clone(),
            };
            filters.entry(event_name).or_default().push(None);
        }
        // Correlate blocks imply a subscription on the source event — the
        // whole point is routing that event into this agent (#334). When
        // `emit:` is declared, the executor publishes that event after
        // rehydration; otherwise the inbound event is delivered directly, so
        // the agent needs to be on the bus for it.
        for correlate in &self.decl.correlates {
            let event_name = correlate
                .node
                .emit
                .as_ref()
                .map(|e| e.node.clone())
                .unwrap_or_else(|| correlate.node.event_type.node.clone());
            filters.entry(event_name).or_default().push(None);
        }
        // A `mode: wake` webhook publishes its `emit:` event after rehydrating
        // this agent, so it implies the subscription when the event has none
        // yet; an explicit subscription keeps its filter (#768).
        for webhook in &self.decl.webhooks {
            if matches!(
                webhook.node.mode.as_ref().map(|m| m.node),
                Some(crate::ast::ScheduleMode::Wake)
            ) {
                if let Some(emit) = &webhook.node.emit {
                    filters
                        .entry(emit.node.clone())
                        .or_insert_with(|| vec![None]);
                }
            }
        }

        let capacity = self.inbox_capacity;
        let (tx, rx) = mpsc::channel(capacity);
        // A previous instance of this agent may have died without running
        // its shutdown path (warden abort, panic): forget its dead
        // subscriptions before this instance registers (#576).
        bus_guard.prune_closed();
        for (event_name, name_filters) in &filters {
            // The bus never evaluates filters — that is agent-side — so
            // the registered one only feeds subscription introspection.
            let bus_filter = name_filters.iter().flatten().next().cloned();
            if self.bus_token {
                bus_guard.subscribe_instance_into(
                    event_name,
                    &self.decl.name.node,
                    self.identity.instance_id,
                    bus_filter,
                    tx.clone(),
                );
            } else {
                bus_guard.subscribe_into(event_name, &self.decl.name.node, bus_filter, tx.clone());
            }
        }
        // Every live sender belongs to the bus now: dropping ours lets the
        // receiver observe "all senders dropped" once the bus forgets us.
        drop(tx);

        self.event_bus = Some(bus.clone());
        self.executor = self.executor.clone().with_event_bus(bus.clone());
        self.event_inbox = Some(InboxGuard::new(
            rx,
            self.executor.tracer().cloned(),
            self.decl.name.node.clone(),
        ));
        self.event_filters = filters;
        self
    }

    /// Stop this agent's timers and background commands.
    fn stop_resources(&mut self) {
        self.timer_engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_all();

        if let Some(mgr) = self.executor.command_manager() {
            let mut mgr = mgr.lock().unwrap_or_else(|e| e.into_inner());
            mgr.shutdown_all();
        }
    }

    /// Stop resources, then release the worktree lease, awaiting its removal
    /// when this agent holds the last lease (#904).
    async fn release_resources(&mut self) {
        self.process_state.begin_settling();
        self.stop_resources();
        self.executor.release_working_dir().await;
    }

    /// Drop-time cleanup: stop resources and let the lease go without waiting.
    fn cleanup_resources(&mut self) {
        self.stop_resources();
        // Releasing the working-dir lease closes, drains and removes the
        // worktree once the last holder lets go (#904). The removal waits for
        // process reservations, so background commands shut down above still
        // count until they are reaped.
        self.executor.clear_working_dir();
    }

    /// Stop resources, shut down (draining emitted events), then await the
    /// worktree release (#904).
    async fn finish_run(&mut self, reason: &'static str) -> Result<(), RuntimeError> {
        self.process_state.begin_settling();
        self.stop_resources();
        let shutdown = self.shutdown(reason).await;
        self.process_state.mark_settled();
        self.executor.release_working_dir().await;
        shutdown
    }

    /// End a startup rejection: its result stands once the resources are
    /// released and the error exit is traced (#904).
    async fn fail_before_run(&mut self, err: RuntimeError) -> Result<(), RuntimeError> {
        self.release_resources().await;
        self.trace_error_exit();
        self.process_state.mark_settled();
        Err(err)
    }

    /// Dispatch positional arguments to a handler: each argument binds to
    /// `arg_N` and to its name from [`positional_handler_names`] — a declared
    /// event's fields in declaration order, otherwise the handler's
    /// parameters. The pool has checked the count when the handler declares
    /// parameters.
    pub(crate) async fn dispatch_positional(
        &self,
        event: &str,
        args: Vec<ConfidentValue>,
    ) -> Result<Option<ConfidentValue>, RuntimeError> {
        let handler = handler_for_event(&self.decl, event);
        let event_decl = declared_event(self.executor.program(), event);
        let params = positional_handler_params(handler, event_decl, &args);
        self.dispatch(event, params).await
    }

    /// Trace an early error exit that returns before `shutdown()` (#637).
    fn trace_error_exit(&mut self) {
        self.shutdown_traced = true;
        if let Some(t) = self.executor.tracer() {
            t.agent_shutdown(&self.decl.name.node, "error");
        }
    }

    /// Run the agent event loop until it ends, or cut it off when the stop
    /// limit ran out after `retire "<name>"` asked it to finish (#904).
    pub async fn run(&mut self) -> Result<(), RuntimeError> {
        self.arm_for_run();
        let process_state = self.process_state.clone();
        {
            let mut cancel = process_state.cancel_receiver();
            let mut inner = Box::pin(self.run_inner());
            tokio::select! {
                biased;
                _ = async { let _ = cancel.wait_for(|requested| *requested).await; } => {
                    // A decided result is not cut off: finish_run and
                    // release_resources are bounded and return it (#904).
                    if process_state.is_finalizing() {
                        return inner.as_mut().await;
                    }
                }
                result = &mut inner => return result,
            }
        }
        self.abort_run();
        Ok(())
    }

    /// Cut the run off after the stop limit: stop its resources and report the
    /// process ended without draining what the unfinished handler emitted.
    fn abort_run(&mut self) {
        drop(self.event_inbox.take());
        self.cleanup_resources();
        if self.armed_for_run && !self.shutdown_traced {
            if let Some(t) = self.executor.tracer() {
                t.agent_shutdown(&self.decl.name.node, "aborted");
            }
            self.shutdown_traced = true;
        }
        self.live_claim = None;
        if let Some(owner) = self.run_owner.as_ref() {
            owner.forget_instance(&self.identity.instance_id);
        }
        self.process_state.mark_ended();
    }

    /// Run the agent event loop: receive events from the bus and timer expiry
    /// events, dispatch to handlers, and drain emitted events back through the bus.
    /// Returns when all event channels are closed.
    async fn run_inner(&mut self) -> Result<(), RuntimeError> {
        let mut retire = self.process_state.retire_receiver();
        if let Some(err) = self.startup_error.take() {
            return self.fail_before_run(err).await;
        }
        // Reserve the declaration's live identity before any handler can write
        // shared state (#601).
        if self.live_claim.is_none() {
            if let Some(ref storage) = self.storage {
                let has_shared_state = match declaration_has_shared_state(storage, &self.decl) {
                    Ok(has) => has,
                    Err(err) => {
                        return self.fail_before_run(err).await;
                    }
                };
                if has_shared_state {
                    match LiveStateClaim::acquire(storage.clone(), &self.decl.name.node) {
                        Some(claim) => self.live_claim = Some(claim),
                        None => {
                            return self
                                .fail_before_run(RuntimeError::DuplicateAgentState {
                                    agent: self.decl.name.node.clone(),
                                })
                                .await;
                        }
                    }
                }
            }
        }
        // Two-phase startup (#545): wait for the system to finish subscribing
        // every agent before `on start` dispatches. `wait_for` returns at once
        // when the flag already reads `true`, so a warden restart after the
        // gate opened — and any agent without a gate — never waits. A sender
        // dropped before opening the gate refuses the agent: no `on start`.
        if let Some(gate) = self.start_gate.as_mut() {
            if gate.wait_for(|open| *open).await.is_err() {
                return self.fail_before_run(spawn_refused()).await;
            }
        }
        // Partial-startup teardown seals the owner while the gate is still
        // closed, so a stopped owner also refuses here (#640).
        if self
            .run_owner
            .as_ref()
            .is_some_and(|owner| owner.is_stopped())
        {
            return self.fail_before_run(spawn_refused()).await;
        }

        if !self.restored_memory_keys.is_empty() || self.restored_lifecycle.is_some() {
            if let Some(t) = self.executor.tracer() {
                t.agent_state_restored(
                    &self.decl.name.node,
                    &self.restored_memory_keys,
                    self.restored_lifecycle.as_deref(),
                );
            }
        }

        // Emit AgentStarted lifecycle event (issue #255)
        if let Some(t) = self.executor.tracer() {
            t.agent_started(&self.decl.name.node, std::process::id());
        }

        // `retire "<name>"` arrived before any handler ran: end like a plain
        // retire without starting work (#904).
        if *retire.borrow() {
            self.finish_run("retire").await?;
            return Ok(());
        }

        // Auto-dispatch the `on start` handler when the agent comes up (issue #273).
        // Closes a Composition gap: agents declaring `on start` previously needed an
        // external event-bus trigger to fire it, leaving the handler dormant under
        // `forge run`. Auto-firing makes start a true lifecycle event so agents can
        // self-initialize (memory setup, banners, kicking off work).
        let has_start_handler = self
            .decl
            .handlers
            .iter()
            .any(|h| h.node.event.node == "start");
        if has_start_handler {
            match self.dispatch("start", HashMap::new()).await {
                Ok(_) => {
                    // Drain any events the start handler emitted into the bus.
                    if let Err(err) = self.drain_event_sink().await {
                        self.release_resources().await;
                        self.trace_error_exit();
                        return Err(err);
                    }
                }
                Err(RuntimeError::RetireSignal) => {
                    // Agent retired during start: publish what it emitted
                    // before retiring, then shut down.
                    self.finish_run("retire").await?;
                    return Ok(());
                }
                Err(e @ RuntimeError::Exit(_)) => {
                    self.finish_run("exit").await?;
                    return Err(e);
                }
                Err(e) => {
                    self.finish_run("error").await?;
                    return Err(e);
                }
            }
        }

        // Read the single inbox directly: every subscription delivers into it
        // in publish order, and there is no per-subscription forwarder task to
        // merge, race or join on the way out (#575, #576).
        let mut inbox = match self.event_inbox.take() {
            Some(guard) => guard,
            // No bus attached: an already-closed channel, so `run()` behaves
            // exactly as it did with no receivers — the timer arm still drives
            // the loop.
            None => InboxGuard::new(
                mpsc::channel(1).1,
                self.executor.tracer().cloned(),
                self.decl.name.node.clone(),
            ),
        };

        let shutdown_reason: &'static str;
        loop {
            // A retire asked while the last handler ran wins over queued
            // events; the handler already delivered its emits and saved state.
            if *retire.borrow() {
                shutdown_reason = "retire";
                break;
            }
            let step: Result<Option<&'static str>, RuntimeError> = tokio::select! {
                msg = inbox.recv() => {
                    match msg {
                        Some(payload) => self.handle_event_payload(payload).await,
                        None => Ok(Some("channel_closed")),
                    }
                }
                fired = self.timer_rx.recv() => {
                    match fired {
                        Some(timer_event) => {
                            match self.handle_timer_fired(timer_event).await {
                                Ok(()) => self.drain_event_sink().await.map(|_| None),
                                Err(RuntimeError::RetireSignal) => Ok(Some("retire")),
                                Err(e) => Err(e),
                            }
                        }
                        None => Ok(None),
                    }
                }
                _ = async { let _ = retire.wait_for(|requested| *requested).await; } => {
                    Ok(Some("retire"))
                }
            };
            match step {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    shutdown_reason = reason;
                    break;
                }
                Err(e) => {
                    // Hand the inbox back so `shutdown` drops the receiver
                    // after draining what the failing handler emitted: the bus
                    // then sees the channel closed and forgets this agent
                    // (#576).
                    self.event_inbox = Some(inbox);
                    // Publish what the failing handler emitted before giving up.
                    let reason = if matches!(e, RuntimeError::Exit(_)) {
                        "exit"
                    } else {
                        "error"
                    };
                    self.finish_run(reason).await?;
                    return Err(e);
                }
            }
        }

        // Publish what the last handler emitted, close the inbox, let the bus
        // forget this agent, then trace AgentShutdown (issue #255). The inbox
        // goes back to `self` first: `run()` took it out for the loop, so
        // `shutdown` must own it again to drop the receiver after the drain,
        // before `prune_closed` runs (#576).
        self.event_inbox = Some(inbox);
        self.finish_run(shutdown_reason).await?;

        Ok(())
    }

    /// Dispatch one inbox event: skip it unless a registration for its name is
    /// unfiltered or one of the registered filters accepts it, then run the
    /// handler and publish whatever it emitted.
    async fn handle_event_payload(
        &mut self,
        payload: EventPayload,
    ) -> Result<Option<&'static str>, RuntimeError> {
        if !self.accepts(&payload).await? {
            return Ok(None);
        }

        let event_name = payload.event_name.clone();
        let mut params = payload.fields.clone();
        for (i, val) in payload.args.iter().enumerate() {
            params
                .entry(format!("arg{}", i))
                .or_insert_with(|| val.clone());
        }
        params.insert("event".to_string(), event_record(&payload.fields));

        match self.dispatch(&event_name, params).await {
            Ok(_) => {
                self.drain_event_sink().await?;
                Ok(None)
            }
            Err(RuntimeError::RetireSignal) => Ok(Some("retire")),
            Err(e) => Err(e),
        }
    }

    /// True when this agent handles the payload: an unfiltered registration for
    /// its event name, or any registered filter accepting it. Declaring the
    /// same event twice therefore handles one published event once (#575).
    async fn accepts(&self, payload: &EventPayload) -> Result<bool, RuntimeError> {
        let Some(filters) = self.event_filters.get(&payload.event_name) else {
            return Ok(false);
        };
        for filter in filters {
            if self.should_handle(payload, filter).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Shut the agent down once the bus was attached (#575, #576). Every exit
    /// from `run()` — retire from `on start`, retire from an event or timer
    /// handler, error, closed channel — goes through here, so no path forgets
    /// to publish pending emits and unsubscribe.
    async fn shutdown(&mut self, reason: &'static str) -> Result<(), RuntimeError> {
        // Mark the instance stopping first so wake admission never hands it a
        // wake and waits for its registry entry to leave instead (#768).
        self.process_state.mark_stopping();
        self.drain_event_sink().await?;
        // Close the inbox while holding the bus write guard, then prune: no
        // publish can slip between the close and the prune (#768).
        let closed_inbox = if let Some(bus) = self.event_bus.clone() {
            let mut bus_guard = bus.write().await;
            let mut inbox = self.event_inbox.take();
            if let Some(ref mut guard) = inbox {
                guard.close();
            }
            bus_guard.prune_closed();
            inbox
        } else {
            self.event_inbox.take()
        };
        // Dropping the guard drains accepted events the agent never read.
        drop(closed_inbox);
        if let Some(t) = self.executor.tracer() {
            self.shutdown_traced = true;
            t.agent_shutdown(&self.decl.name.node, reason);
        }
        Ok(())
    }

    /// Handle a timer expiry: update state, dispatch to `on timer_name.expired` handler.
    pub async fn handle_timer_fired(&self, fired: TimerFired) -> Result<(), RuntimeError> {
        // Update synchronous timer state
        {
            let mut ctx = self.context.lock().unwrap();
            ctx.timer_manager.expire(&fired.timer_name);
        }

        // Build handler event name: "{timer_name}.expired"
        let event_name = format!("{}.expired", fired.timer_name);

        // Build params — include context if present
        let mut params = HashMap::new();
        if let Some(context_val) = fired.context {
            // Bind as first positional param name from handler, or "context"
            let handler = self
                .decl
                .handlers
                .iter()
                .find(|h| h.node.event.node == event_name);
            if let Some(h) = handler {
                if let Some(first_param) = h.node.params.first() {
                    params.insert(first_param.node.name.clone(), context_val);
                } else {
                    params.insert("context".to_string(), context_val);
                }
            } else {
                params.insert("context".to_string(), context_val);
            }
        }

        // Dispatch — missing handler is not an error for timers
        match self.dispatch(&event_name, params).await {
            Ok(_) => {}
            Err(RuntimeError::Unsupported(msg)) if msg.contains("no handler") => {}
            Err(e) => return Err(e),
        }

        Ok(())
    }

    /// Evaluate a subscription filter against an event payload.
    async fn should_handle(
        &self,
        payload: &EventPayload,
        filter: &Option<Spanned<Expr>>,
    ) -> Result<bool, RuntimeError> {
        match filter {
            None => Ok(true),
            Some(filter_expr) => {
                let mut env = Env::new();
                // Bind each field directly
                for (name, val) in &payload.fields {
                    env.bind(name, val.clone());
                }
                // Bind "event" as a record for dot-access (event.room_id)
                env.bind("event", event_record(&payload.fields));
                // Bind agent memory so filters like
                // `subscribe LearnedInsight where category == memory.topic`
                // can resolve `memory.*` the same way handler bodies do.
                // Without this binding the filter eval errors, the agent
                // task crashes, and the warden restarts it — with N crashes
                // within the retry window tripping the circuit breaker.
                {
                    let ctx = self.context.lock().unwrap();
                    env.bind("memory", ctx.memory.to_record());
                }
                let result = self.executor.eval_expr(filter_expr, &mut env).await?;
                Ok(truthy(&result))
            }
        }
    }

    /// Drain emitted events from the EventSink and publish them through the bus.
    /// Lock ordering: AgentContext mutex released before EventBus RwLock acquired.
    async fn drain_event_sink(&self) -> Result<(), RuntimeError> {
        let (emitted, forwards) = {
            let mut ctx = self.context.lock().unwrap();
            let emitted = std::mem::take(&mut ctx.event_sink.emitted);
            let forwards = std::mem::take(&mut ctx.event_sink.forwards);
            (emitted, forwards)
        };

        if let Some(ref bus) = self.event_bus {
            let bus_guard = bus.read().await;
            // A stopped run publishes nothing: drop the buffered emits (#650).
            if self
                .run_owner
                .as_ref()
                .is_some_and(|owner| owner.is_stopped())
            {
                return Ok(());
            }
            for event in emitted {
                let payload = EventPayload {
                    event_name: event.name,
                    args: event.args,
                    source_agent: self.decl.name.node.clone(),
                    fields: event.fields,
                };
                bus_guard.publish(&payload);
            }
            for (val, target) in forwards {
                if let Value::Text(target_agent) = &target.value {
                    let payload = EventPayload {
                        event_name: "forward".to_string(),
                        args: vec![val],
                        source_agent: self.decl.name.node.clone(),
                        fields: HashMap::new(),
                    };
                    bus_guard.forward(&payload, target_agent);
                }
            }
        }
        Ok(())
    }

    /// Apply a fail policy when a requires guard fails.
    async fn apply_fail_policy(
        &self,
        on_fail: &Option<Spanned<FailPolicy>>,
        env: &mut Env,
    ) -> Result<Option<ConfidentValue>, RuntimeError> {
        match on_fail {
            None
            | Some(Spanned {
                node: FailPolicy::Silent,
                ..
            }) => {
                // Silent rejection
                Ok(None)
            }
            Some(Spanned {
                node: FailPolicy::Log,
                ..
            }) => {
                eprintln!("[forge] requires guard failed (log)");
                Ok(None)
            }
            Some(Spanned {
                node: FailPolicy::Give(expr),
                ..
            }) => {
                let val = self.executor.eval_expr(expr, env).await?;
                Ok(Some(val))
            }
            Some(Spanned {
                node: FailPolicy::Escalate,
                ..
            }) => {
                let mut ctx = self.context.lock().unwrap();
                ctx.event_sink
                    .escalations
                    .push("requires_guard".to_string());
                Ok(None)
            }
            Some(Spanned {
                node: FailPolicy::Crash,
                ..
            }) => Err(RuntimeError::FlowError(
                "requires guard failed: crash policy".to_string(),
            )),
        }
    }
}

fn truthy(cv: &ConfidentValue) -> bool {
    match &cv.value {
        Value::Bool(b) => *b,
        Value::Text(s) => !s.is_empty(),
        Value::Number(n) => *n != 0.0,
        Value::Unit => false,
        Value::List(v) | Value::Array(v) => !v.is_empty(),
        Value::Record(m) => !m.is_empty(),
    }
}

/// The whole-event record keeps the lowest confidence of its fields (#851).
fn event_record(fields: &HashMap<String, ConfidentValue>) -> ConfidentValue {
    let confidence = min_confidence(fields.values());
    ConfidentValue::combined(Value::Record(fields.clone()), confidence)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Span, Spanned};
    use crate::llm::providers::mock::MockProvider;
    use crate::runtime::storage::ForgeStorage;

    fn spanned<T>(node: T) -> Spanned<T> {
        Spanned::new(node, Span { start: 0, end: 0 })
    }

    const RETIRING_HANDLER: &str = r#"event Ping
  n: Number

agent retirer
  subscribe Ping
  on Ping(n: Number)
    retire
"#;

    const EXITING_HANDLER: &str = r#"event Ping
  n: Number

agent exiter
  subscribe Ping
  on Ping(n: Number)
    proc.exit(7)
"#;

    fn mock_registry() -> Arc<ProviderRegistry> {
        let mock = MockProvider::new("mock").with_default("mock response");
        let mut registry = ProviderRegistry::new("mock");
        registry.register("mock", Arc::new(mock));
        Arc::new(registry)
    }

    async fn dispatch_retire(
        storage: Option<Arc<ForgeStorage>>,
    ) -> (
        Result<Option<ConfidentValue>, RuntimeError>,
        Vec<(String, serde_json::Value)>,
    ) {
        let program = crate::parser::parse(RETIRING_HANDLER).expect("parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let tracer = Tracer::with_capture();
        let agent = AgentProcess::new(
            decl,
            None,
            mock_registry(),
            Some(tracer.clone()),
            program,
            storage,
            None,
            None,
        );
        let mut params = HashMap::new();
        params.insert(
            "n".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        let result = agent.dispatch("Ping", params).await;
        (result, tracer.captured_log())
    }

    fn completed_events(log: &[(String, serde_json::Value)]) -> Vec<&serde_json::Value> {
        log.iter()
            .filter(|(name, value)| {
                name == "HandlerCompleted"
                    && value["agent"] == "retirer"
                    && value["handler"] == "Ping"
            })
            .map(|(_, value)| value)
            .collect()
    }

    #[tokio::test]
    async fn retire_handler_traces_one_success_handler_completed() {
        let (result, log) = dispatch_retire(None).await;
        assert!(
            matches!(result, Err(RuntimeError::RetireSignal)),
            "retire must still return RetireSignal, got {result:?}"
        );
        let completed = completed_events(&log);
        assert_eq!(
            completed.len(),
            1,
            "expected exactly one HandlerCompleted, got {completed:?}"
        );
        assert_eq!(completed[0]["status"], "success");
    }

    #[tokio::test]
    async fn retire_handler_failed_save_traces_one_error_handler_completed() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
        storage.set_fail_writes(true);

        let (result, log) = dispatch_retire(Some(storage)).await;
        assert!(
            matches!(result, Err(RuntimeError::Storage { .. })),
            "failed save must surface the storage error, got {result:?}"
        );
        let completed = completed_events(&log);
        assert_eq!(
            completed.len(),
            1,
            "expected exactly one HandlerCompleted, got {completed:?}"
        );
        assert_eq!(completed[0]["status"], "error");
    }

    async fn dispatch_exit(
        storage: Option<Arc<ForgeStorage>>,
    ) -> (
        Result<Option<ConfidentValue>, RuntimeError>,
        Vec<(String, serde_json::Value)>,
    ) {
        let program = crate::parser::parse(EXITING_HANDLER).expect("parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let tracer = Tracer::with_capture();
        let agent = AgentProcess::new(
            decl,
            None,
            mock_registry(),
            Some(tracer.clone()),
            program,
            storage,
            None,
            None,
        );
        let mut params = HashMap::new();
        params.insert(
            "n".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        let result = agent.dispatch("Ping", params).await;
        (result, tracer.captured_log())
    }

    fn exit_completed_events(log: &[(String, serde_json::Value)]) -> Vec<&serde_json::Value> {
        log.iter()
            .filter(|(name, value)| {
                name == "HandlerCompleted"
                    && value["agent"] == "exiter"
                    && value["handler"] == "Ping"
            })
            .map(|(_, value)| value)
            .collect()
    }

    fn shutdown_events(log: &[(String, serde_json::Value)]) -> Vec<&serde_json::Value> {
        log.iter()
            .filter(|(name, value)| name == "AgentShutdown" && value["agent"] == "exiter")
            .map(|(_, value)| value)
            .collect()
    }

    #[tokio::test]
    async fn exit_handler_traces_one_exit_handler_completed() {
        let (result, log) = dispatch_exit(None).await;
        assert!(
            matches!(result, Err(RuntimeError::Exit(7))),
            "proc.exit must still return Exit(7), got {result:?}"
        );
        let completed = exit_completed_events(&log);
        assert_eq!(
            completed.len(),
            1,
            "expected exactly one HandlerCompleted, got {completed:?}"
        );
        assert_eq!(completed[0]["status"], "exit");
    }

    #[tokio::test]
    async fn exit_handler_failed_save_traces_one_error_handler_completed() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
        storage.set_fail_writes(true);

        let (result, log) = dispatch_exit(Some(storage)).await;
        assert!(
            matches!(result, Err(RuntimeError::Storage { .. })),
            "failed save must win over proc.exit, got {result:?}"
        );
        let completed = exit_completed_events(&log);
        assert_eq!(
            completed.len(),
            1,
            "expected exactly one HandlerCompleted, got {completed:?}"
        );
        assert_eq!(completed[0]["status"], "error");
    }

    #[tokio::test]
    async fn run_on_start_exit_traces_exit_shutdown_reason() {
        let program = crate::parser::parse(
            r#"agent exiter
  on start
    proc.exit(7)
"#,
        )
        .expect("parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let tracer = Tracer::with_capture();
        let mut agent = AgentProcess::new(
            decl,
            None,
            mock_registry(),
            Some(tracer.clone()),
            program,
            None,
            None,
            None,
        );

        let result = agent.run().await;
        assert!(
            matches!(result, Err(RuntimeError::Exit(7))),
            "run must return Exit(7), got {result:?}"
        );
        let log = tracer.captured_log();
        let completed: Vec<_> = log
            .iter()
            .filter(|(name, value)| {
                name == "HandlerCompleted"
                    && value["agent"] == "exiter"
                    && value["handler"] == "start"
            })
            .map(|(_, value)| value)
            .collect();
        assert_eq!(completed.len(), 1, "{log:?}");
        assert_eq!(completed[0]["status"], "exit");
        let shutdowns = shutdown_events(&log);
        assert_eq!(shutdowns.len(), 1, "{log:?}");
        assert_eq!(shutdowns[0]["reason"], "exit");
    }

    #[tokio::test]
    async fn run_on_start_exit_failed_save_keeps_storage_error() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
        storage.set_fail_writes(true);
        let program = crate::parser::parse(
            r#"agent exiter
  on start
    proc.exit(7)
"#,
        )
        .expect("parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let tracer = Tracer::with_capture();
        let mut agent = AgentProcess::new(
            decl,
            None,
            mock_registry(),
            Some(tracer.clone()),
            program,
            Some(storage),
            None,
            None,
        );

        let result = agent.run().await;
        assert!(
            matches!(result, Err(RuntimeError::Storage { .. })),
            "failed save must win over proc.exit, got {result:?}"
        );
        let log = tracer.captured_log();
        let completed: Vec<_> = log
            .iter()
            .filter(|(name, value)| {
                name == "HandlerCompleted"
                    && value["agent"] == "exiter"
                    && value["handler"] == "start"
            })
            .map(|(_, value)| value)
            .collect();
        assert_eq!(completed.len(), 1, "{log:?}");
        assert_eq!(completed[0]["status"], "error");
        let shutdowns = shutdown_events(&log);
        assert_eq!(shutdowns.len(), 1, "{log:?}");
        assert_eq!(shutdowns[0]["reason"], "error");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_while_finish_run_waits_for_the_bus_keeps_the_storage_error() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(ForgeStorage::open(&dir.path().join("store.redb")).unwrap());
        storage.set_fail_writes(true);
        let program = crate::parser::parse(
            r#"agent exiter
  on start
    proc.exit(7)
"#,
        )
        .expect("parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let tracer = Tracer::with_capture();
        let bus = EventBus::new_shared(Some(tracer.clone()));
        let mut agent = AgentProcess::new(
            decl,
            None,
            mock_registry(),
            Some(tracer.clone()),
            program,
            Some(storage),
            None,
            None,
        )
        .with_event_bus(bus.clone())
        .await;
        let state = agent.process_state();
        // Hold the bus write guard so shutdown suspends draining events after
        // the result is decided but before it settles.
        let guard = bus.write().await;
        let handle = tokio::spawn(async move { agent.run().await });
        let start = std::time::Instant::now();
        while state.get() != crate::runtime::instance_registry::ProcessState::Stopping {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "the agent did not begin shutdown"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        state.request_cancel();
        drop(guard);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("the cancelled run did not finish after the bus was released")
            .expect("agent task panicked");
        assert!(
            matches!(result, Err(RuntimeError::Storage { .. })),
            "cancellation during finish_run must not discard the storage error, got {result:?}"
        );
    }

    // ── StateMachine tests ───────────────────────────────────────

    #[test]
    fn state_machine_initial_state() {
        let decl = StatesDecl {
            name: spanned("Phase".into()),
            transitions: vec![spanned(StateTransition {
                from: spanned("idle".into()),
                to: spanned("active".into()),
                condition: None,
            })],
        };
        let sm = StateMachine::new(&decl);
        assert_eq!(sm.current, "idle");
    }

    #[test]
    fn state_machine_valid_transition() {
        let decl = StatesDecl {
            name: spanned("Phase".into()),
            transitions: vec![
                spanned(StateTransition {
                    from: spanned("idle".into()),
                    to: spanned("active".into()),
                    condition: None,
                }),
                spanned(StateTransition {
                    from: spanned("active".into()),
                    to: spanned("done".into()),
                    condition: None,
                }),
            ],
        };
        let mut sm = StateMachine::new(&decl);
        assert!(sm.transition("active").is_ok());
        assert_eq!(sm.current, "active");
        assert!(sm.transition("done").is_ok());
        assert_eq!(sm.current, "done");
    }

    #[test]
    fn state_machine_invalid_transition() {
        let decl = StatesDecl {
            name: spanned("Phase".into()),
            transitions: vec![spanned(StateTransition {
                from: spanned("idle".into()),
                to: spanned("active".into()),
                condition: None,
            })],
        };
        let mut sm = StateMachine::new(&decl);
        assert!(sm.transition("done").is_err());
    }

    // ── TimerManager tests ───────────────────────────────────────

    #[test]
    fn timer_start_cancel() {
        let fields = vec![spanned(TimerField {
            name: spanned("timeout".into()),
            duration: spanned(Duration {
                value: 10,
                unit: DurationUnit::Minutes,
            }),
        })];
        let mut tm = TimerManager::new(&fields);
        assert_eq!(tm.state("timeout"), Some(&TimerState::Idle));
        tm.start("timeout").unwrap();
        assert_eq!(tm.state("timeout"), Some(&TimerState::Running));
        tm.cancel("timeout").unwrap();
        assert_eq!(tm.state("timeout"), Some(&TimerState::Idle));
    }

    #[test]
    fn timer_unknown_errors() {
        let mut tm = TimerManager::empty();
        assert!(tm.start("bogus").is_err());
    }

    // ── StuckDetector tests ──────────────────────────────────────

    #[test]
    fn stuck_not_enough_turns() {
        let mut sd = StuckDetector::new(3);
        sd.record_turn(TurnRecord {
            response_text: "hi".into(),
            confidence: Some(0.9),
            memory_hash: 1,
            input_hash: 1,
        });
        sd.record_turn(TurnRecord {
            response_text: "hi".into(),
            confidence: Some(0.9),
            memory_hash: 1,
            input_hash: 1,
        });
        assert!(!sd.is_stuck());
    }

    #[test]
    fn stuck_similar_responses() {
        let mut sd = StuckDetector::new(3);
        for _ in 0..3 {
            sd.record_turn(TurnRecord {
                response_text: "I cannot help with that request".into(),
                confidence: Some(0.9),
                memory_hash: 42,
                input_hash: 42,
            });
        }
        assert!(sd.is_stuck());
    }

    #[test]
    fn stuck_low_confidence() {
        let mut sd = StuckDetector::new(3);
        for _ in 0..3 {
            sd.record_turn(TurnRecord {
                response_text: format!("response {}", rand_text()),
                confidence: Some(0.3),
                memory_hash: 42,
                input_hash: 42,
            });
        }
        assert!(sd.is_stuck());
    }

    #[test]
    fn unknown_confidence_is_neither_stuck_nor_hallucinating() {
        let mut sd = StuckDetector::new(3);
        for i in 0..3 {
            sd.record_turn(TurnRecord {
                response_text: format!("different response {i}"),
                confidence: None,
                memory_hash: i,
                input_hash: i,
            });
        }
        assert!(!sd.is_stuck());
        assert!(!sd.is_hallucinating());
        // One unknown in the window defeats the full-window checks.
        let mut sd = StuckDetector::new(3);
        for (i, confidence) in [Some(0.1), Some(0.1), None].into_iter().enumerate() {
            sd.record_turn(TurnRecord {
                response_text: format!("different response {i}"),
                confidence,
                memory_hash: i as u64,
                input_hash: i as u64,
            });
        }
        assert!(!sd.is_stuck());
        assert!(!sd.is_hallucinating());
    }

    #[test]
    fn zero_threshold_keeps_base_signal() {
        // `if stuck for 0 turns` has an empty window on the base revision:
        // the average is NaN, and `all` holds for the empty window.
        let sd = StuckDetector::new(0);
        assert!(sd.is_hallucinating());
        assert!(sd.is_stuck());
        assert!(!StuckDetector::new(3).is_hallucinating());
    }

    #[test]
    fn not_stuck_different_responses() {
        let mut sd = StuckDetector::new(3);
        sd.record_turn(TurnRecord {
            response_text: "hello there friend".into(),
            confidence: Some(0.9),
            memory_hash: 1,
            input_hash: 1,
        });
        sd.record_turn(TurnRecord {
            response_text: "goodbye world now".into(),
            confidence: Some(0.9),
            memory_hash: 2,
            input_hash: 2,
        });
        sd.record_turn(TurnRecord {
            response_text: "something completely different here".into(),
            confidence: Some(0.9),
            memory_hash: 3,
            input_hash: 3,
        });
        assert!(!sd.is_stuck());
    }

    /// Different events, alike answers, unchanged memory: work, not a loop.
    #[test]
    fn not_stuck_same_answer_different_events() {
        let mut sd = StuckDetector::new(3);
        for event in ["Alpha", "Beta", "Gamma"] {
            sd.record_turn(TurnRecord {
                response_text: "I cannot help with that request".into(),
                confidence: Some(0.9),
                memory_hash: 42,
                input_hash: input_hash(event, &HashMap::new()),
            });
        }
        assert!(!sd.is_stuck());
    }

    /// Same event, different field values: not the same input.
    #[test]
    fn not_stuck_same_event_different_values() {
        let mut sd = StuckDetector::new(3);
        for n in 0..3u64 {
            sd.record_turn(TurnRecord {
                response_text: "I cannot help with that request".into(),
                confidence: Some(0.9),
                memory_hash: 42,
                input_hash: input_hash(
                    "Ping",
                    &HashMap::from([(
                        "n".to_string(),
                        ConfidentValue::deterministic(Value::Number(n as f64)),
                    )]),
                ),
            });
        }
        assert!(!sd.is_stuck());
    }

    /// Same event and same field values, alike answers, unchanged memory:
    /// still stuck.
    #[test]
    fn stuck_same_event_same_values() {
        let mut sd = StuckDetector::new(3);
        for _ in 0..3 {
            sd.record_turn(TurnRecord {
                response_text: "I cannot help with that request".into(),
                confidence: Some(0.9),
                memory_hash: 42,
                input_hash: input_hash(
                    "Ping",
                    &HashMap::from([(
                        "n".to_string(),
                        ConfidentValue::deterministic(Value::Number(1.0)),
                    )]),
                ),
            });
        }
        assert!(sd.is_stuck());
    }

    /// A timer handler with no field values is the same input on every tick,
    /// so alike answers on every tick are still stuck, as before.
    #[test]
    fn stuck_timer_tick_same_input() {
        let mut sd = StuckDetector::new(3);
        for _ in 0..3 {
            sd.record_turn(TurnRecord {
                response_text: "tick".into(),
                confidence: Some(0.9),
                memory_hash: 42,
                input_hash: input_hash("idle.expired", &HashMap::new()),
            });
        }
        assert!(sd.is_stuck());
    }

    /// Low confidence is not gated on the input: different inputs with a
    /// full low-confidence window are still stuck.
    #[test]
    fn stuck_low_confidence_across_different_inputs() {
        let mut sd = StuckDetector::new(3);
        for (i, event) in ["Alpha", "Beta", "Gamma"].into_iter().enumerate() {
            sd.record_turn(TurnRecord {
                response_text: format!("different answer {i}"),
                confidence: Some(0.3),
                memory_hash: i as u64,
                input_hash: input_hash(event, &HashMap::new()),
            });
        }
        assert!(sd.is_stuck());
    }

    /// `input_hash` does not depend on the field iteration order.
    #[test]
    fn input_hash_is_order_independent() {
        let mut a = HashMap::new();
        a.insert(
            "x".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        a.insert(
            "y".to_string(),
            ConfidentValue::deterministic(Value::Text("hi".into())),
        );
        let mut b = HashMap::new();
        b.insert(
            "y".to_string(),
            ConfidentValue::deterministic(Value::Text("hi".into())),
        );
        b.insert(
            "x".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        assert_eq!(input_hash("Ping", &a), input_hash("Ping", &b));
        assert_ne!(
            input_hash("Ping", &a),
            input_hash("Pong", &a),
            "the event name is part of the input"
        );
    }

    /// The serialised values keep their types and record field names: `[1]`
    /// is not `["1"]`, and a record's value depends on its field names.
    #[test]
    fn input_hash_distinguishes_list_element_types_and_record_field_names() {
        let num = ConfidentValue::deterministic(Value::List(vec![ConfidentValue::deterministic(
            Value::Number(1.0),
        )]));
        let text = ConfidentValue::deterministic(Value::List(vec![ConfidentValue::deterministic(
            Value::Text("1".into()),
        )]));
        assert_ne!(
            input_hash("Ping", &HashMap::from([("v".to_string(), num)])),
            input_hash("Ping", &HashMap::from([("v".to_string(), text)])),
            "[1] and [\"1\"] are different inputs"
        );
        let field_a = ConfidentValue::deterministic(Value::Record(HashMap::from([(
            "a".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        )])));
        let field_b = ConfidentValue::deterministic(Value::Record(HashMap::from([(
            "b".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        )])));
        assert_ne!(
            input_hash("Ping", &HashMap::from([("r".to_string(), field_a)])),
            input_hash("Ping", &HashMap::from([("r".to_string(), field_b)])),
            "records with different field names are different inputs"
        );
        let custom = |name: &str| {
            let text = ConfidentValue::deterministic(Value::Text(name.into()));
            let value = ConfidentValue::deterministic(Value::Record(HashMap::from([(
                "_0".to_string(),
                ConfidentValue::deterministic(Value::Number(1.0)),
            )])));
            ConfidentValue::deterministic(Value::Record(HashMap::from([
                ("_type".to_string(), text),
                ("_value".to_string(), value),
            ])))
        };
        assert_ne!(
            input_hash("Ping", &HashMap::from([("v".to_string(), custom("Foo"))])),
            input_hash("Ping", &HashMap::from([("v".to_string(), custom("Bar"))])),
            "the name of a custom type is part of the input"
        );
        let list = |confidence| {
            let item = ConfidentValue {
                confidence: Some(confidence),
                ..ConfidentValue::deterministic(Value::Number(1.0))
            };
            ConfidentValue::deterministic(Value::List(vec![item]))
        };
        assert_eq!(
            input_hash("Ping", &HashMap::from([("v".to_string(), list(0.9))])),
            input_hash("Ping", &HashMap::from([("v".to_string(), list(0.8))])),
            "the confidence of an element is not part of the input"
        );
        let mut first_fields = HashMap::new();
        first_fields.insert(
            "a".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        first_fields.insert(
            "b".to_string(),
            ConfidentValue::deterministic(Value::Text("two".into())),
        );
        let mut second_fields = HashMap::new();
        second_fields.insert(
            "b".to_string(),
            ConfidentValue::deterministic(Value::Text("two".into())),
        );
        second_fields.insert(
            "a".to_string(),
            ConfidentValue::deterministic(Value::Number(1.0)),
        );
        let first = ConfidentValue::deterministic(Value::Record(first_fields));
        let second = ConfidentValue::deterministic(Value::Record(second_fields));
        assert_eq!(
            input_hash("Ping", &HashMap::from([("r".to_string(), first)])),
            input_hash("Ping", &HashMap::from([("r".to_string(), second)])),
            "record field insertion order must not change the input hash"
        );
    }

    // ── Jaccard similarity tests ─────────────────────────────────

    #[test]
    fn jaccard_identical() {
        assert!((jaccard_similarity("hello world", "hello world") - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn jaccard_disjoint() {
        assert!((jaccard_similarity("hello world", "foo bar") - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn jaccard_partial() {
        let sim = jaccard_similarity("the quick brown fox", "the quick red fox");
        assert!(sim > 0.5 && sim < 1.0);
    }

    fn rand_text() -> String {
        // Just unique enough for testing
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!(
            "{}",
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    // ── EventSink tests ──────────────────────────────────────────

    #[test]
    fn event_sink_collects() {
        let mut sink = EventSink::new();
        sink.emitted.push(EmittedEvent {
            name: "TestEvent".into(),
            args: vec![],
            fields: HashMap::new(),
        });
        sink.escalations.push("human".into());
        assert_eq!(sink.emitted.len(), 1);
        assert_eq!(sink.escalations.len(), 1);
    }
}
