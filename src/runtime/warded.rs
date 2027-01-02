// FORGE warded runtime — issue #24
// Orchestrates agent lifecycle management: spawns agents as tokio tasks,
// monitors for crashes/stuck, and executes warden response decisions.

use std::collections::{HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, OwnedRwLockReadGuard};
use tokio::task::JoinHandle;

use crate::ast::*;
use crate::llm::registry::ProviderRegistry;
use uuid::Uuid;

use serde::Serialize;
use tokio::sync::RwLock;

use crate::runtime::agent::{
    declaration_has_shared_state, AgentProcess, AgentSignal, LiveStateClaim,
};
use crate::runtime::agent_lifecycle::AgentHandle;
use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use crate::runtime::executor::{is_fatal_state_error, RunRecord, RuntimeError};
use crate::runtime::instance_registry::{
    detached_terminal, InstanceRegistry, ProcessState, SharedInstanceRegistry,
};
use crate::runtime::task_owner::{spawn_refused, RunOwner, SPAWN_REFUSED};
use crate::runtime::warden::{duration_to_ms, FailureSignal, WardAction, Warden};
use crate::tracer::{AgentIdentity, Tracer};

// ── Introspection Snapshot ─────────────────────────────────────────────────

/// Read-only snapshot of warden state for introspection (issue #139).
#[derive(Debug, Clone, Serialize)]
pub struct WardenSnapshot {
    pub name: String,
    pub managed_agents: Vec<String>,
    pub degraded_agents: Vec<String>,
    pub retry_counts: HashMap<String, u64>,
    pub circuit_breaker_tripped: bool,
}

/// Shared handle for HTTP handlers to read warden snapshots.
pub type SharedWardenSnapshots = Arc<RwLock<Vec<WardenSnapshot>>>;

// ── AgentBlueprint ──────────────────────────────────────────────────────────

/// Everything needed to (re)create an agent process.
#[derive(Clone)]
pub struct AgentBlueprint {
    pub decl: AgentDecl,
    pub states: Option<StatesDecl>,
    pub program: Program,
    pub registry: Arc<ProviderRegistry>,
    pub tracer: Option<Tracer>,
    pub skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    /// Source files for runtime call-site locations (#821).
    pub source: Option<crate::runtime::executor::SourceFiles>,
}

// ── ManagedAgent ────────────────────────────────────────────────────────────

/// A running agent managed by a warden.
pub struct ManagedAgent {
    pub blueprint: AgentBlueprint,
    pub handle: JoinHandle<Result<(), RuntimeError>>,
    pub instance_id: Uuid,
    /// Number of nudges this instance has received, matched against the
    /// `nudges` count a self-signal carries when it was sent.
    nudges: u64,
    /// The instance has ended and `handle` only carries its result to the loop.
    ended: bool,
}

/// A refusal or failure of a wake request to the warden (#737).
#[derive(Debug)]
pub enum WakeError {
    /// The agent was escalated and handed to a person.
    Escalated,
    /// The agent is between stop and restart, or its end awaits the loop.
    Restarting,
    /// The system's `max_agents` limit is already reached.
    MaxAgents(usize),
    /// The run has stopped or the warden is ending.
    Stopped,
    /// Shared state could not be read or claimed.
    Storage(RuntimeError),
    /// Any other spawn failure.
    Spawn(String),
}

/// The warden's answer to a wake request (#737): a fresh instance with the
/// bus read guard under which its registration is published, or a live
/// instance the lifecycle should look up again.
pub enum WakeReply {
    Started(AgentHandle, OwnedRwLockReadGuard<EventBus>),
    AlreadyLive,
}

impl std::fmt::Debug for WakeReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Started(handle, _) => f.debug_tuple("Started").field(handle).finish(),
            Self::AlreadyLive => f.write_str("AlreadyLive"),
        }
    }
}

/// One wake request taken up by the warden's supervision loop (#737).
pub struct WakeRequest {
    pub agent_name: String,
    pub reply: tokio::sync::oneshot::Sender<Result<WakeReply, WakeError>>,
}

/// One admitted replacement to announce once the action's spawns are done (#703).
struct RestartRecord {
    agent_name: String,
    identity: AgentIdentity,
    cause: &'static str,
    retry_count: u64,
}

/// One started instance with what a wake needs to publish under its
/// registration guard (#737).
struct SpawnedAgent {
    identity: AgentIdentity,
    handle: AgentHandle,
    bus_guard: OwnedRwLockReadGuard<EventBus>,
}

impl SpawnedAgent {
    fn into_identity(self) -> AgentIdentity {
        self.identity
    }
}

// ── WardedRuntime ───────────────────────────────────────────────────────────

/// Async orchestrator that spawns agents and monitors them using the Warden policy engine.
pub struct WardedRuntime {
    pub warden: Warden,
    agents: HashMap<String, ManagedAgent>,
    /// Last identity spawned per managed name (#680), kept across instance
    /// removal: `remove_agents`, `poll_agents` and `forget_finished_instance`
    /// drop the running instance, not its lineage, so every recreation chains
    /// to the instance it replaced.
    lineage: HashMap<String, AgentIdentity>,
    blueprints: HashMap<String, AgentBlueprint>,
    event_bus: SharedEventBus,
    instance_registry: SharedInstanceRegistry,
    storage: Option<crate::runtime::storage::SharedStorage>,
    /// The starting `forge run`'s record (#550); `None` keeps each agent's
    /// private buffers.
    run_record: Option<RunRecord>,
    signal_tx: mpsc::Sender<AgentSignal>,
    signal_rx: mpsc::Receiver<AgentSignal>,
    /// Wake requests from the owning lifecycle (#737): one channel per warden.
    wake_tx: mpsc::Sender<WakeRequest>,
    wake_rx: mpsc::Receiver<WakeRequest>,
    start: Instant,
    /// Agents that have been escalated and removed from active supervision.
    /// The wiki continues running with degraded features for these agents.
    pub degraded_agents: HashSet<String>,
    /// Shared snapshot handle updated on state changes (for introspection).
    shared_snapshots: Option<SharedWardenSnapshots>,
    /// System start gate (#545): handed to each spawned agent so `on start`
    /// waits until the system has subscribed everyone. `None` — a warden used
    /// on its own — never waits.
    start_gate: Option<tokio::sync::watch::Receiver<bool>>,
    /// Latched once the retry cap trips so later snapshots keep the terminal state.
    terminal_circuit_breaker: bool,
    /// Run owner of the enclosing system (#640); `None` — a standalone warden
    /// keeps its existing behaviour.
    run_owner: Option<RunOwner>,
    /// Event inbox capacity handed to every agent this warden spawns,
    /// including restarts (#607).
    inbox_capacity: usize,
    /// Overflow watch receiver taken by `SystemRuntime` before the start gate
    /// opens (#607); `None` reads the bus at the start of `run`.
    overflow_rx: Option<tokio::sync::watch::Receiver<Option<RuntimeError>>>,
    /// Restarts waiting out their backoff pause (#880): the failing agent is
    /// already stopped, and the loop respawns it (with its scope) at `due`.
    pending_restarts: HashMap<String, PendingRestart>,
    /// Consecutive failures per agent, for the restart backoff (#880).
    consecutive_failures: HashMap<String, u64>,
    /// When the current instance of each agent was spawned (#880): an agent
    /// that runs for `BACKOFF_RESET_AFTER` without a failure restarts its
    /// streak from the beginning.
    running_since: HashMap<String, tokio::time::Instant>,
    /// Keep waiting for requests and signals after every agent ended, until
    /// the server stops (#632, #737).
    serve_lifetime: bool,
    /// System-wide agent limit, applied to the starts asked for by a wake (#737).
    max_agents: Option<usize>,
}

/// One deferred restart (#880): `action` is the resolved response, kept
/// until `due` so `after N` / `max_retries` counts, already made at the
/// failure, are not re-made when the restart finally happens.
/// `scope_targets` captures each sibling's name and current instance id at
/// the failure. When the restart is due, only a sibling whose current
/// `ManagedAgent` is still that instance and is still running is restarted
/// with the failing agent: one escalated, released and adopted as a new
/// instance, restarted by its own policy, or already finished during the
/// pause is left alone.
struct PendingRestart {
    action: WardAction,
    due: tokio::time::Instant,
    scope_targets: Vec<(String, Uuid)>,
}

impl WardedRuntime {
    /// Build a WardedRuntime from a WardenDecl and a Program.
    /// Finds AgentDecl and StatesDecl by name from the program's items.
    pub fn new(
        warden_decl: WardenDecl,
        program: &Program,
        registry: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
    ) -> Self {
        // Collect agent and states declarations from the program
        let mut agent_decls: HashMap<String, AgentDecl> = HashMap::new();
        let mut states_decls: HashMap<String, StatesDecl> = HashMap::new();

        for item in &program.items {
            match &item.node {
                TopLevel::Agent(a) => {
                    agent_decls.insert(a.name.node.clone(), a.as_ref().clone());
                }
                TopLevel::States(s) => {
                    states_decls.insert(s.name.node.clone(), s.clone());
                }
                _ => {}
            }
        }

        // Build blueprints for each managed agent
        let mut blueprints = HashMap::new();
        for managed_name in &warden_decl.manages {
            if let Some(agent_decl) = agent_decls.get(&managed_name.node) {
                let states = agent_decl
                    .lifecycle
                    .as_ref()
                    .and_then(|lc| states_decls.get(&lc.node))
                    .cloned();

                blueprints.insert(
                    managed_name.node.clone(),
                    AgentBlueprint {
                        decl: agent_decl.clone(),
                        states,
                        program: program.clone(),
                        registry: registry.clone(),
                        tracer: tracer.clone(),
                        skill_executor: None,
                        source: None,
                    },
                );
            }
        }

        let (signal_tx, signal_rx) = mpsc::channel::<AgentSignal>(64);
        let (wake_tx, wake_rx) = mpsc::channel::<WakeRequest>(64);

        let event_bus: SharedEventBus =
            Arc::new(tokio::sync::RwLock::new(EventBus::new(tracer.clone())));

        let instance_registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));

        Self {
            warden: Warden::new(warden_decl, tracer),
            agents: HashMap::new(),
            lineage: HashMap::new(),
            blueprints,
            event_bus,
            instance_registry,
            signal_tx,
            signal_rx,
            wake_tx,
            wake_rx,
            start: Instant::now(),
            degraded_agents: HashSet::new(),
            storage: None,
            run_record: None,
            shared_snapshots: None,
            start_gate: None,
            terminal_circuit_breaker: false,
            run_owner: None,
            inbox_capacity: crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY,
            overflow_rx: None,
            pending_restarts: HashMap::new(),
            consecutive_failures: HashMap::new(),
            running_since: HashMap::new(),
            serve_lifetime: false,
            max_agents: None,
        }
    }

    /// Build a WardedRuntime that shares an existing event bus and instance registry,
    /// used by SystemRuntime to coordinate across multiple wardens.
    pub fn with_shared_infrastructure(
        warden_decl: WardenDecl,
        program: &Program,
        registry: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        event_bus: SharedEventBus,
        instance_registry: SharedInstanceRegistry,
        skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    ) -> Self {
        // Collect agent and states declarations from the program
        let mut agent_decls: HashMap<String, AgentDecl> = HashMap::new();
        let mut states_decls: HashMap<String, StatesDecl> = HashMap::new();

        for item in &program.items {
            match &item.node {
                TopLevel::Agent(a) => {
                    agent_decls.insert(a.name.node.clone(), a.as_ref().clone());
                }
                TopLevel::States(s) => {
                    states_decls.insert(s.name.node.clone(), s.clone());
                }
                _ => {}
            }
        }

        // Build blueprints for each managed agent
        let mut blueprints = HashMap::new();
        for managed_name in &warden_decl.manages {
            if let Some(agent_decl) = agent_decls.get(&managed_name.node) {
                let states = agent_decl
                    .lifecycle
                    .as_ref()
                    .and_then(|lc| states_decls.get(&lc.node))
                    .cloned();

                blueprints.insert(
                    managed_name.node.clone(),
                    AgentBlueprint {
                        decl: agent_decl.clone(),
                        states,
                        program: program.clone(),
                        registry: registry.clone(),
                        tracer: tracer.clone(),
                        skill_executor: skill_executor.clone(),
                        source: None,
                    },
                );
            }
        }

        let (signal_tx, signal_rx) = mpsc::channel::<AgentSignal>(64);
        let (wake_tx, wake_rx) = mpsc::channel::<WakeRequest>(64);

        Self {
            warden: Warden::new(warden_decl, tracer),
            agents: HashMap::new(),
            lineage: HashMap::new(),
            blueprints,
            event_bus,
            instance_registry,
            signal_tx,
            signal_rx,
            wake_tx,
            wake_rx,
            start: Instant::now(),
            degraded_agents: HashSet::new(),
            storage: None,
            run_record: None,
            shared_snapshots: None,
            start_gate: None,
            terminal_circuit_breaker: false,
            run_owner: None,
            inbox_capacity: crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY,
            overflow_rx: None,
            pending_restarts: HashMap::new(),
            consecutive_failures: HashMap::new(),
            running_since: HashMap::new(),
            serve_lifetime: false,
            max_agents: None,
        }
    }

    /// Get a reference to the shared event bus.
    pub fn event_bus(&self) -> &SharedEventBus {
        &self.event_bus
    }

    /// Get a reference to the shared instance registry.
    pub fn instance_registry(&self) -> &SharedInstanceRegistry {
        &self.instance_registry
    }

    /// Clone the signal sender for external injection (issue #143).
    pub fn signal_sender(&self) -> mpsc::Sender<AgentSignal> {
        self.signal_tx.clone()
    }

    /// Clone the wake request sender for the owning lifecycle (#737).
    pub fn wake_sender(&self) -> mpsc::Sender<WakeRequest> {
        self.wake_tx.clone()
    }

    /// Stay alive after every agent ended until the server stops (#737).
    pub(crate) fn set_serve_lifetime(&mut self, serve_lifetime: bool) {
        self.serve_lifetime = serve_lifetime;
    }

    /// Apply the system-wide agent limit to the starts asked for by a wake (#737).
    pub(crate) fn set_max_agents(&mut self, max_agents: Option<usize>) {
        self.max_agents = max_agents;
    }

    /// Return the list of managed agent names (from blueprints).
    pub fn managed_agent_names(&self) -> Vec<String> {
        self.blueprints.keys().cloned().collect()
    }

    /// Attach a shared snapshot handle for introspection.
    pub fn with_shared_snapshots(mut self, snaps: SharedWardenSnapshots) -> Self {
        self.shared_snapshots = Some(snaps);
        self
    }

    /// Replace the event bus (call before spawning agents).
    pub fn set_event_bus(&mut self, bus: SharedEventBus) {
        self.event_bus = bus;
    }

    /// Replace the instance registry (call before spawning agents).
    pub fn set_instance_registry(&mut self, registry: SharedInstanceRegistry) {
        self.instance_registry = registry;
    }

    /// Inject shared storage so agents can use data.store/data.get.
    pub fn set_storage(&mut self, storage: crate::runtime::storage::SharedStorage) {
        self.storage = Some(storage);
    }

    /// Hand the starting run's observable record (#550) to every agent spawned
    /// from here, including warden restarts. Call before `spawn_all`.
    pub fn set_run_record(&mut self, record: RunRecord) {
        self.run_record = Some(record);
    }

    /// Hand the enclosing system's run owner to every agent spawned from here
    /// (#613, #640). Call before `spawn_all`, so the seal a terminal stop
    /// performs covers every managed agent; the stop also aborts each handle it
    /// drops, for a caller that attaches the owner later (#655).
    pub fn set_run_owner(&mut self, owner: RunOwner) {
        self.run_owner = Some(owner);
    }

    /// Hand the configured event inbox capacity to every spawned agent (#607).
    pub fn set_inbox_capacity(&mut self, capacity: usize) {
        self.inbox_capacity = capacity;
    }

    /// Carry source text into agents this warden spawns and restarts (#821).
    pub(crate) fn set_source(&mut self, source: Option<crate::runtime::executor::SourceFiles>) {
        for blueprint in self.blueprints.values_mut() {
            blueprint.source = source.clone();
        }
    }

    /// Hand the system start gate to every agent spawned from here (#545).
    /// Call before `spawn_all`.
    pub fn set_start_gate(&mut self, gate: tokio::sync::watch::Receiver<bool>) {
        self.start_gate = Some(gate);
    }

    /// Hand the system's overflow watch receiver to this warden so `run` does
    /// not need a bus read lock before supervising (#607). Call before the
    /// start gate opens.
    pub fn set_overflow_rx(&mut self, rx: tokio::sync::watch::Receiver<Option<RuntimeError>>) {
        self.overflow_rx = Some(rx);
    }

    /// Build a read-only snapshot of current warden state.
    pub fn snapshot(&self) -> WardenSnapshot {
        let now_ms = self.timestamp_ms();
        let retry_counts: HashMap<String, u64> = self
            .warden
            .retry_tracker
            .all_counts()
            .iter()
            .map(|((agent, ft), count)| (format!("{}:{:?}", agent, ft), *count))
            .collect();
        let managed_agents = self
            .agents
            .keys()
            .chain(
                self.pending_restarts
                    .keys()
                    .filter(|name| !self.agents.contains_key(*name)),
            )
            .filter(|name| self.blueprints.contains_key(*name))
            .cloned()
            .collect();
        WardenSnapshot {
            name: self.warden.decl.name.node.clone(),
            managed_agents,
            degraded_agents: self
                .degraded_agents
                .iter()
                .filter(|name| self.blueprints.contains_key(*name))
                .cloned()
                .collect(),
            retry_counts,
            circuit_breaker_tripped: self.terminal_circuit_breaker
                || self.warden.circuit_breaker_tripped(now_ms),
        }
    }

    /// Push current snapshot to the shared handle (if wired).
    async fn update_shared_snapshot(&self) {
        if let Some(ref shared) = self.shared_snapshots {
            let snap = self.snapshot();
            let mut guard = shared.write().await;
            // Replace our entry (find by name) or append
            if let Some(pos) = guard.iter().position(|s| s.name == snap.name) {
                guard[pos] = snap;
            } else {
                guard.push(snap);
            }
        }
    }

    fn timestamp_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Build one reserved warden event payload (#703). Every field of the
    /// schema is present with a deterministic value (`""` / `0` / `false` when
    /// unknown).
    fn warden_event_payload(
        &self,
        name: &str,
        mut fields: HashMap<String, Value>,
    ) -> Option<EventPayload> {
        let schema = reserved_event_fields(name)?;
        for (field, type_name) in schema {
            fields
                .entry((*field).to_string())
                .or_insert_with(|| match type_name {
                    TypeName::Number => Value::Number(0.0),
                    TypeName::Bool => Value::Bool(false),
                    _ => Value::Text(String::new()),
                });
        }
        let fields = fields
            .into_iter()
            .map(|(name, value)| (name, ConfidentValue::deterministic(value)))
            .collect();
        Some(EventPayload {
            event_name: name.to_string(),
            args: Vec::new(),
            source_agent: format!("warden:{}", self.warden.decl.name.node),
            fields,
        })
    }

    /// Publish one reserved warden event (#703). Never awaits delivery and
    /// never fails; a stopped run publishes nothing.
    async fn publish_warden_event(&self, name: &str, fields: HashMap<String, Value>) {
        let Some(payload) = self.warden_event_payload(name, fields) else {
            return;
        };
        let bus = self.event_bus.read().await;
        if self
            .run_owner
            .as_ref()
            .is_some_and(|owner| owner.is_stopped())
        {
            return;
        }
        bus.publish(&payload);
    }

    fn warden_event_identity(
        &self,
        agent_name: &str,
        identity: Option<&AgentIdentity>,
    ) -> HashMap<String, Value> {
        let mut fields = HashMap::new();
        fields.insert(
            "warden_name".to_string(),
            Value::Text(self.warden.decl.name.node.clone()),
        );
        fields.insert(
            "agent_name".to_string(),
            Value::Text(agent_name.to_string()),
        );
        if let Some(identity) = identity {
            fields.insert(
                "instance_id".to_string(),
                Value::Text(identity.instance_id.to_string()),
            );
            fields.insert(
                "attempt".to_string(),
                Value::Number(identity.attempt as f64),
            );
        }
        fields
    }

    async fn publish_restarts(&self, restarts: &[RestartRecord]) {
        for restart in restarts {
            let mut fields =
                self.warden_event_identity(&restart.agent_name, Some(&restart.identity));
            fields.insert(
                "previous_instance_id".to_string(),
                Value::Text(
                    restart
                        .identity
                        .previous_instance_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                ),
            );
            fields.insert("cause".to_string(), Value::Text(restart.cause.to_string()));
            fields.insert(
                "retry_count".to_string(),
                Value::Number(restart.retry_count as f64),
            );
            self.publish_warden_event("WardenRestarted", fields).await;
        }
    }

    fn escalation_fields(
        &self,
        action: &WardAction,
        identity: Option<&AgentIdentity>,
        terminal: bool,
    ) -> HashMap<String, Value> {
        let mut fields = self.warden_event_identity(&action.agent_name, identity);
        fields.insert(
            "cause".to_string(),
            Value::Text(action.failure_type.as_str().to_string()),
        );
        fields.insert(
            "retry_count".to_string(),
            Value::Number(action.retry_count as f64),
        );
        fields.insert("terminal".to_string(), Value::Bool(terminal));
        fields
    }

    async fn publish_escalation(
        &self,
        action: &WardAction,
        identity: Option<&AgentIdentity>,
        terminal: bool,
    ) {
        let fields = self.escalation_fields(action, identity, terminal);
        self.publish_warden_event("WardenEscalated", fields).await;
    }

    /// Best-effort terminal escalation (#703): wait once, bounded, for the bus
    /// write guard; under that guard unsubscribe the failing instance, skip
    /// publishing if the run is stopped, then publish before the terminal stop.
    /// A guarded-out terminal event must never hold the stop.
    async fn publish_terminal_escalation(
        &mut self,
        action: &WardAction,
        identity: Option<&AgentIdentity>,
    ) {
        let Some(payload) = self.warden_event_payload(
            "WardenEscalated",
            self.escalation_fields(action, identity, true),
        ) else {
            return;
        };
        let instance_id = identity
            .as_ref()
            .map(|identity| identity.instance_id)
            .or_else(|| {
                self.agents
                    .get(&action.agent_name)
                    .map(|agent| agent.instance_id)
            });
        let bus = self.event_bus.clone();
        let Ok(mut bus_guard) = tokio::time::timeout(TERMINAL_EVENT_BUS_LIMIT, bus.write()).await
        else {
            return;
        };
        if let Some(instance_id) = instance_id {
            bus_guard.unsubscribe_instance(&instance_id);
        }
        if self
            .run_owner
            .as_ref()
            .is_some_and(|owner| owner.is_stopped())
        {
            return;
        }
        bus_guard.publish(&payload);
    }

    /// Spawn all managed agents as tokio tasks.
    pub async fn spawn_all(&mut self) -> Result<(), RuntimeError> {
        let names: Vec<String> = self.blueprints.keys().cloned().collect();
        let mut started = Vec::new();
        for name in names {
            if self.agents.contains_key(&name) {
                continue;
            }
            match self.spawn_one(&name).await {
                Ok(_) => started.push(name),
                Err(err) => {
                    let stopped = self.stop_agents(&started).await;
                    let err = merge_stopped_error(err, stopped);
                    self.update_shared_snapshot().await;
                    return Err(err);
                }
            }
        }
        // Trace supervision tree after startup
        self.trace_supervision_tree();
        self.update_shared_snapshot().await;
        Ok(())
    }

    /// Emit a supervision tree trace event showing active and degraded agents.
    fn trace_supervision_tree(&self) {
        if let Some(tracer) = self.warden.tracer() {
            let active: Vec<&str> = self
                .agents
                .keys()
                .filter(|name| self.blueprints.contains_key(*name))
                .map(|s| s.as_str())
                .collect();
            let degraded: Vec<&str> = self
                .degraded_agents
                .iter()
                .filter(|name| self.blueprints.contains_key(*name))
                .map(|s| s.as_str())
                .collect();
            tracer.supervision_tree(&self.warden.decl.name.node, &active, &degraded);
        }
    }

    /// Spawn a single agent by name.
    ///
    /// The first instance of a managed name is attempt 1; every later spawn is
    /// a replacement of the last identity this warden built for that name
    /// (#680) — a Restart/Replace/Downgrade subject and each scope
    /// sibling advance their own lineage independently of `RetryTracker`,
    /// which counts failures per type.
    async fn spawn_one(&mut self, name: &str) -> Result<SpawnedAgent, RuntimeError> {
        self.spawn_within(name, None).await
    }

    /// `spawn_one`, refused if `max_agents` instances are active. Checked under
    /// the registry guard that registers the instance, so that two wardens
    /// cannot take the same free slot (#737).
    async fn spawn_within(
        &mut self,
        name: &str,
        max_agents: Option<usize>,
    ) -> Result<SpawnedAgent, RuntimeError> {
        let blueprint = self.blueprints.get(name).cloned().ok_or_else(|| {
            RuntimeError::Unsupported(format!("no blueprint for agent '{}'", name))
        })?;
        // Reserve the declaration's live identity before stored state is read,
        // as `SystemRuntime::spawn_unsupervised` does (#601, #615). A restart
        // still stops and joins the old instance before this call, so the old
        // claim is already released.
        let live_claim = if let Some(ref storage) = self.storage {
            if declaration_has_shared_state(storage, &blueprint.decl)? {
                Some(
                    LiveStateClaim::acquire(storage.clone(), &blueprint.decl.name.node)
                        .ok_or_else(|| RuntimeError::DuplicateAgentState {
                            agent: blueprint.decl.name.node.clone(),
                        })?,
                )
            } else {
                None
            }
        } else {
            None
        };

        // Candidate identity for this spawn: it enters the lineage only once the
        // instance is admitted into supervision, with `self.agents` (both
        // branches below), so a refused or cancelled spawn leaves no
        // predecessor that never started (#680 review).
        let identity = match self.lineage.get(name) {
            Some(previous) => AgentIdentity::replacement_of(previous),
            None => AgentIdentity::new(name),
        };

        let mut process = AgentProcess::new_with_identity(
            identity.clone(),
            blueprint.decl.clone(),
            blueprint.states.as_ref(),
            blueprint.registry.clone(),
            blueprint.tracer.clone(),
            blueprint.program.clone(),
            self.storage.clone(),
            Some(self.instance_registry.clone()),
            None,
        )
        .with_inbox_capacity(self.inbox_capacity)
        .with_warden_signal(self.signal_tx.clone());
        if let Some(source) = blueprint.source.clone() {
            process = process.with_source_files(Some(source));
        }
        if let Some(claim) = live_claim {
            process = process.with_live_claim(claim);
        }
        if let Some(err) = process.take_startup_error() {
            return Err(err);
        }

        // Write into the starting run's record (#550), including warden restarts.
        if let Some(ref record) = self.run_record {
            process = process
                .with_shared_output(record.output.clone())
                .with_stdout_echo(record.stdout_echo)
                .with_cost_tracker_opt(record.cost_tracker.clone());
        }

        // Attach skill executor if available (#276)
        if let Some(ref se) = blueprint.skill_executor {
            process = process.with_skill_executor(se.clone());
        }

        if let Some(ref gate) = self.start_gate {
            process = process.with_start_gate(gate.clone());
        }

        let instance_id = process.identity().instance_id;
        let process_state = process.process_state();
        let context_ref = process.context().clone();
        let agent_handle = AgentHandle {
            alias: name.to_string(),
            agent_name: name.to_string(),
            instance_id,
            memory_keys_restored: process.restored_memory_keys().to_vec(),
            was_already_live: false,
        };
        if let Some(owner) = self.run_owner.clone() {
            // Admission under the system's run owner (#640 decisions 5 and 6):
            // identity before subscription, registry write guard then bus write
            // guard, and no suspension point after the guards are taken. The
            // bus guard is downgraded, not dropped, so a wake publishes under
            // the same registration guard (#737).
            process = process.with_identity_token().with_run_owner(owner.clone());
            let mut registry = self.instance_registry.write().await;
            if owner.is_stopped() {
                return Err(spawn_refused());
            }
            if let Some(max) = max_agents.filter(|max| registry.active_count() >= *max) {
                return Err(RuntimeError::MaxAgents(max));
            }
            let mut bus_guard = self.event_bus.clone().write_owned().await;
            if owner.is_stopped() {
                return Err(spawn_refused());
            }
            process = process.subscribe_with_guard(&self.event_bus, &mut bus_guard);
            registry.register_with_id_with_context_and_state(
                instance_id,
                name,
                None,
                context_ref,
                process_state,
            );
            if !owner.own_instance(instance_id) {
                registry.unregister(&instance_id);
                bus_guard.unsubscribe_instance(&instance_id);
                return Err(spawn_refused());
            }
            process.arm_for_run();
            let handle = match owner.try_spawn(async move { process.run().await }) {
                Some(handle) => handle,
                None => {
                    registry.unregister(&instance_id);
                    bus_guard.unsubscribe_instance(&instance_id);
                    owner.forget_instance(&instance_id);
                    return Err(spawn_refused());
                }
            };
            self.lineage.insert(name.to_string(), identity.clone());
            self.running_since
                .insert(name.to_string(), tokio::time::Instant::now());
            self.agents.insert(
                name.to_string(),
                ManagedAgent {
                    blueprint: blueprint.clone(),
                    handle,
                    instance_id,
                    nudges: 0,
                    ended: false,
                },
            );
            let bus_guard = bus_guard.downgrade();
            drop(registry);
            return Ok(SpawnedAgent {
                identity,
                handle: agent_handle,
                bus_guard,
            });
        }

        // Lock order: instance registry, then event bus (no path takes them in
        // reverse). Keep the registry write guard until the subscriptions exist
        // so no observer sees a live instance before it is on the bus (#575).
        process = process.with_identity_token();
        let mut registry = self.instance_registry.write().await;
        if let Some(max) = max_agents.filter(|max| registry.active_count() >= *max) {
            return Err(RuntimeError::MaxAgents(max));
        }
        let mut bus_guard = self.event_bus.clone().write_owned().await;
        process = process.subscribe_with_guard(&self.event_bus, &mut bus_guard);
        registry.register_with_id_with_context_and_state(
            instance_id,
            name,
            None,
            context_ref,
            process_state,
        );
        let handle = tokio::spawn(async move { process.run().await });

        self.lineage.insert(name.to_string(), identity.clone());
        self.running_since
            .insert(name.to_string(), tokio::time::Instant::now());
        self.agents.insert(
            name.to_string(),
            ManagedAgent {
                blueprint: blueprint.clone(),
                handle,
                instance_id,
                nudges: 0,
                ended: false,
            },
        );

        let bus_guard = bus_guard.downgrade();
        drop(registry);
        Ok(SpawnedAgent {
            identity,
            handle: agent_handle,
            bus_guard,
        })
    }

    /// Stop one agent: forget its registry entry and bus subscriptions before
    /// aborting it and waiting under the shared `STOP_JOIN_LIMIT` (#576).
    /// Returns the terminal error of the joined task, if it ended with one.
    async fn stop_agent(&mut self, name: &str) -> Option<RuntimeError> {
        self.stop_agents(&[name.to_string()]).await
    }

    /// Stop a group of agents: unregister and unsubscribe every one of them
    /// before aborting, then wait for the whole group under one shared
    /// `STOP_JOIN_LIMIT` (#576). `abort()` only lands at the task's next
    /// `.await`, and a task inside a synchronous call must not stall the
    /// supervision loop — nor multiply the bound by the group size.
    /// Returns the terminal error of a joined task: a fatal state error wins
    /// over budget, exit, retry-limit and inbox-overflow errors, otherwise
    /// the first one in stop order is kept (#904).
    async fn stop_agents(&mut self, names: &[String]) -> Option<RuntimeError> {
        let stopped = self.remove_agents(names).await;
        if stopped.is_empty() {
            return None;
        }
        let names: Vec<String> = stopped.iter().map(|(name, _)| name.clone()).collect();
        let deadline = tokio::time::Instant::now() + STOP_JOIN_LIMIT;
        let mut terminal: Option<RuntimeError> = None;
        let mut all_stopped = true;
        for (_, handle) in stopped {
            match tokio::time::timeout_at(deadline, handle).await {
                Ok(Ok(Err(err))) => {
                    terminal = keep_terminal_error(terminal, err);
                }
                Ok(_) => {}
                Err(_) => {
                    all_stopped = false;
                }
            }
        }
        if !all_stopped {
            eprintln!(
                "[warden] {}: agents {:?} did not all stop within {:?}; continuing \
                 without waiting for them",
                self.warden.decl.name.node, names, STOP_JOIN_LIMIT,
            );
        }
        terminal
    }

    /// Remove agents from supervision, unregister, unsubscribe and forget them
    /// from the owner, and abort their tasks. Without a system owner every
    /// task is aborted before the cleanup locks are taken (#692). Returns the
    /// aborted handles so the caller chooses whether to wait for them.
    async fn remove_agents(
        &mut self,
        names: &[String],
    ) -> Vec<(String, JoinHandle<Result<(), RuntimeError>>)> {
        let removed: Vec<(String, ManagedAgent)> = names
            .iter()
            .filter_map(|name| self.agents.remove(name).map(|agent| (name.clone(), agent)))
            .collect();
        if self.run_owner.is_none() {
            for (_, agent) in &removed {
                agent.handle.abort();
            }
        }
        let mut stopped = Vec::with_capacity(removed.len());
        for (name, agent) in removed {
            self.instance_registry
                .write()
                .await
                .unregister(&agent.instance_id);
            self.event_bus
                .write()
                .await
                .unsubscribe_instance(&agent.instance_id);
            if let Some(owner) = &self.run_owner {
                owner.forget_instance(&agent.instance_id);
            }
            agent.handle.abort();
            stopped.push((name, agent.handle));
        }
        stopped
    }

    /// Stop every agent on a terminal path. Under a system owner the owner is
    /// sealed and the agents are aborted and dropped from supervision without
    /// waiting: the system's single bounded wait and registry/bus sweep cover
    /// them (#640 decision 16). A standalone warden keeps its bounded
    /// `STOP_JOIN_LIMIT` wait. Returns the terminal error of any stopped agent
    /// that ended, merged with the same precedence as [`Self::stop_agents`]
    /// (#904).
    async fn stop_agents_terminal(
        &mut self,
        names: &[String],
        label: &str,
    ) -> Option<RuntimeError> {
        // A terminal stop drops every restart still waiting out its pause.
        self.pending_restarts.clear();
        if let Some(owner) = self.run_owner.clone() {
            // `seal` aborts every task the owner tracks. `WardedRuntime` is
            // public and `spawn_all` may run before `set_run_owner`, so an
            // agent that is not an owner task is aborted per handle (#655).
            owner.seal();
            let mut terminal = None;
            for name in names {
                if let Some(mut agent) = self.agents.remove(name) {
                    // A handle that already finished can be read without
                    // waiting; the rest are aborted and left to the system's
                    // single bounded wait (#640).
                    if agent.handle.is_finished() {
                        if let Ok(Err(err)) = (&mut agent.handle).await {
                            terminal = keep_terminal_error(terminal, err);
                        }
                    } else {
                        agent.handle.abort();
                    }
                }
            }
            terminal
        } else {
            match tokio::time::timeout(STOP_JOIN_LIMIT, self.stop_agents(names)).await {
                Ok(terminal) => terminal,
                Err(_) => {
                    eprintln!(
                        "[warden] {}: stop did not finish within {:?}; continuing to return the {} error",
                        self.warden.decl.name.node, STOP_JOIN_LIMIT, label,
                    );
                    None
                }
            }
        }
    }

    /// End supervision because the run owner is stopped. The terminal stop
    /// seals the owner (idempotent) and aborts every handle still supervised,
    /// including ones the owner never tracked — `spawn_all` may run before
    /// `set_run_owner` — instead of detaching them with the return.
    async fn return_stopped(&mut self) -> Result<(), RuntimeError> {
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let _ = self.stop_agents_terminal(&names, "stop").await;
        Ok(())
    }

    /// Forget a finished instance when its task exits: remove it from the
    /// instance registry and drop its bus subscriptions, before the failure
    /// policy runs (#576).
    async fn forget_finished_instance(&mut self, instance_id: &Uuid) {
        self.instance_registry.write().await.unregister(instance_id);
        self.event_bus
            .write()
            .await
            .unsubscribe_instance(instance_id);
        if let Some(owner) = &self.run_owner {
            owner.forget_instance(instance_id);
        }
    }

    async fn stop_for_overflow(&mut self, error: RuntimeError) -> Result<(), RuntimeError> {
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let stopped = self.stop_agents_terminal(&names, "inbox-overflow").await;
        self.update_shared_snapshot().await;
        Err(merge_stopped_error(error, stopped))
    }

    /// Terminal path for a terminal error (#615, #904): stop every agent in
    /// the group, keep the snapshot current, and return the error. The stop
    /// label names the cause, with storage/fatal state as the default.
    async fn terminal_error(&mut self, error: RuntimeError) -> Result<(), RuntimeError> {
        let label = match &error {
            RuntimeError::BudgetExceeded { .. } => "budget",
            RuntimeError::Exit(_) => "exit",
            RuntimeError::RetryLimitExceeded { .. } => "retry-limit",
            RuntimeError::InboxOverflow { .. } => "inbox-overflow",
            _ => "storage",
        };
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let stopped = self.stop_agents_terminal(&names, label).await;
        self.update_shared_snapshot().await;
        Err(merge_stopped_error(error, stopped))
    }

    /// The main monitoring loop.
    /// Watches for agent crashes (JoinHandle completion) and stuck signals.
    /// Returns when all agents have exited normally or escalation is triggered.
    pub async fn run(&mut self) -> Result<(), RuntimeError> {
        let mut overflow_rx = match self.overflow_rx.clone() {
            Some(rx) => rx,
            None => self.event_bus.read().await.overflow_watch(),
        };
        let mut after_signal = false;
        loop {
            let overflow = overflow_rx.borrow().clone();
            if let Some(err) = overflow {
                return self.stop_for_overflow(err).await;
            }
            // Done only when no agent runs and no restart is waiting out
            // its pause (#880). An idle serving warden waits for wakes unless
            // the owner is stopped; without serve lifetime it ends at once.
            if self.agents.is_empty() && self.pending_restarts.is_empty() {
                if self
                    .run_owner
                    .as_ref()
                    .is_some_and(|owner| owner.is_stopped())
                {
                    return self.return_stopped().await;
                }
                if !self.serve_lifetime {
                    break;
                }
            }
            // The loop waits for the earliest restart due (#880); the other
            // branches still fire during the pause.
            let earliest_due = self
                .pending_restarts
                .values()
                .map(|pending| pending.due)
                .min();
            // A signal goes before a due restart, so that a queued `Shutdown`
            // wins, but only one: a stream of signals must not hold it back.
            let restart_first =
                after_signal && earliest_due.is_some_and(|due| due <= tokio::time::Instant::now());

            tokio::select! {
                biased;
                // An overflow wakes a warden even when every agent is idle.
                _ = overflow_rx.changed() => {
                    let overflow = overflow_rx.borrow().clone();
                    if let Some(err) = overflow {
                        return self.stop_for_overflow(err).await;
                    }
                }
                // Poll for completed agent tasks
                result = poll_agents(&mut self.agents, &self.signal_tx) => {
                    let (name, instance_id, result) = result;
                    let overflow = overflow_rx.borrow().clone();
                    if let Some(err) = overflow {
                        return self.stop_for_overflow(err).await;
                    }
                    match result {
                        Ok(Ok(())) => {
                            // Normal exit — agent finished cleanly
                            self.forget_finished_instance(&instance_id).await;
                        }
                        Ok(Err(runtime_err)) => {
                            self.forget_finished_instance(&instance_id).await;
                            if matches!(&runtime_err, RuntimeError::InboxOverflow { .. }) {
                                let names: Vec<String> = self.agents.keys().cloned().collect();
                                let stopped = self
                                    .stop_agents_terminal(&names, "inbox-overflow")
                                    .await;
                                self.update_shared_snapshot().await;
                                return Err(merge_stopped_error(runtime_err, stopped));
                            }
                            // An exit stops the group and ends supervision
                            // without a warden signal, restart or escalation
                            // (#747).
                            if matches!(&runtime_err, RuntimeError::Exit(_)) {
                                let names: Vec<String> = self.agents.keys().cloned().collect();
                                let stopped = self.stop_agents_terminal(&names, "exit").await;
                                self.update_shared_snapshot().await;
                                return Err(merge_stopped_error(runtime_err, stopped));
                            }
                            if Self::is_stop_refusal(&runtime_err) {
                                // A refused spawn can happen with an open
                                // owner (a dropped start gate): only a
                                // stopped owner takes the stop path, which
                                // seals it. Otherwise stop this warden's
                                // own agents without touching the owner.
                                if self
                                    .run_owner
                                    .as_ref()
                                    .is_some_and(|owner| owner.is_stopped())
                                {
                                    return self.return_stopped().await;
                                }
                                let names: Vec<String> = self.agents.keys().cloned().collect();
                                return self.stop_agents(&names).await.map_or(Ok(()), Err);
                            }
                            if is_fatal_state_error(&runtime_err) {
                                return self.terminal_error(runtime_err).await;
                            }
                            // Budget exhaustion is classified once as Budget,
                            // never also as Crash; it terminates the group and
                            // returns the typed budget error (#602).
                            if matches!(&runtime_err, RuntimeError::BudgetExceeded { .. }) {
                                let fs = FailureSignal {
                                    agent_name: name,
                                    failure_type: FailureType::Budget,
                                    detail: runtime_err.to_string(),
                                };
                                if let Err(err) = self.handle_signal(fs).await {
                                    if is_fatal_state_error(&err) {
                                        return Err(err);
                                    }
                                }
                                return Err(runtime_err);
                            }
                            // A refused spawn under a stopped owner is the stop,
                            // not a crash: no failure signal, no `ward_action`
                            // trace and no restart, and supervision ends here
                            // (#650, #655).
                            if self
                                .run_owner
                                .as_ref()
                                .is_some_and(|owner| owner.is_stopped())
                            {
                                return self.return_stopped().await;
                            }
                            // A handler that exceeded its timeout is a Timeout
                            // failure whether the supervisor reads it here or
                            // from the queued signal (#679): the completion
                            // path and the signal path trace the same action,
                            // so either delivery order produces exactly one.
                            let (failure_type, detail) = match &runtime_err {
                                RuntimeError::HandlerTimeout { .. } => (
                                    FailureType::Timeout,
                                    "handler execution timed out".to_string(),
                                ),
                                RuntimeError::StuckRecoveryFailed { .. } => (
                                    FailureType::Stuck,
                                    runtime_err.to_string(),
                                ),
                                _ => (FailureType::Crash, format!("{:?}", runtime_err)),
                            };
                            let fs = FailureSignal {
                                agent_name: name,
                                failure_type,
                                detail,
                            };
                            self.handle_signal(fs).await?;
                        }
                        Err(join_err) => {
                            self.forget_finished_instance(&instance_id).await;
                            // A cancelled or panicked join while the owner is
                            // stopped is the stop, not a crash: no failure
                            // signal, no `ward_action` trace and no restart,
                            // and supervision ends here (#640 decision 16, #655).
                            if (join_err.is_cancelled() || join_err.is_panic())
                                && self
                                    .run_owner
                                    .as_ref()
                                    .is_some_and(|owner| owner.is_stopped())
                            {
                                return self.return_stopped().await;
                            }
                            let fs = FailureSignal {
                                agent_name: name,
                                failure_type: FailureType::Crash,
                                detail: format!("panic: {}", join_err),
                            };
                            self.handle_signal(fs).await?;
                        }
                    }
                }
                // Check for agent signals (stuck, timeout, hallucination, budget)
                signal = self.signal_rx.recv(), if !restart_first => {
                    after_signal = true;
                    // A stop sealed elsewhere is not a supervision failure, and
                    // a signal that was queued before it is stale: stop acting
                    // and return cleanly without handling it (#655).
                    if self
                        .run_owner
                        .as_ref()
                        .is_some_and(|owner| owner.is_stopped())
                    {
                        return self.return_stopped().await;
                    }
                    let Some(signal) = signal else { break };
                    let overflow = overflow_rx.borrow().clone();
                    if let Some(err) = overflow {
                        return self.stop_for_overflow(err).await;
                    }
                    // Origin gate (#679): a signal an instance sent about
                    // itself acts only while that instance is still the one
                    // under its name. A nested wrapper is dropped rather than
                    // unwrapped again; unwrapped injections pass through.
                    let Some(signal) = self.origin_checked(signal) else {
                        continue;
                    };
                    match signal {
                        AgentSignal::Stuck { agent_name } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Stuck,
                                detail: "stuck detector triggered".to_string(),
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::Timeout { agent_name } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Timeout,
                                detail: "handler execution timed out".to_string(),
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::Hallucination { agent_name, detail } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Hallucination,
                                detail,
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::Contradiction { agent_name, detail, severity } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Contradiction,
                                detail: format!("[{}] {}", severity, detail),
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::BudgetExceeded { agent_name, detail } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Budget,
                                detail,
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::Crash { agent_name } => {
                            let fs = FailureSignal {
                                agent_name,
                                failure_type: FailureType::Crash,
                                detail: "injected crash signal".to_string(),
                            };
                            self.handle_signal(fs).await?;
                        }
                        AgentSignal::Shutdown => {
                            self.pending_restarts.clear();
                            let names: Vec<String> = self.agents.keys().cloned().collect();
                            if let Some(err) = self.stop_agents(&names).await {
                                return self.terminal_error(err).await;
                            }
                            self.update_shared_snapshot().await;
                            break;
                        }
                        // Nested wrappers never unwrap again (#679).
                        AgentSignal::From { .. } => {}
                    }
                }
                _ = async {
                    match earliest_due {
                        Some(due) => tokio::time::sleep_until(due).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    after_signal = false;
                    if self
                        .run_owner
                        .as_ref()
                        .is_some_and(|owner| owner.is_stopped())
                    {
                        return self.return_stopped().await;
                    }
                    let now = tokio::time::Instant::now();
                    let mut due_names: Vec<String> = self
                        .pending_restarts
                        .iter()
                        .filter(|(_, pending)| pending.due <= now)
                        .map(|(name, _)| name.clone())
                        .collect();
                    due_names.sort();
                    for name in due_names {
                        self.execute_due_restart(&name).await?;
                    }
                }
                // A wake request from the owning lifecycle (#737): answer
                // only after the agent is subscribed, and skip a request whose
                // asker gave up before it was taken up.
                request = self.wake_rx.recv() => {
                    let Some(request) = request else { break };
                    if request.reply.is_closed() {
                        continue;
                    }
                    if self
                        .run_owner
                        .as_ref()
                        .is_some_and(|owner| owner.is_stopped())
                    {
                        let _ = request.reply.send(Err(WakeError::Stopped));
                        return self.return_stopped().await;
                    }
                    self.answer_wake_request(request).await;
                }
            }

            // A stop sealed by another warden (or the system) is not a
            // supervision failure: stop acting and return cleanly.
            if self
                .run_owner
                .as_ref()
                .is_some_and(|owner| owner.is_stopped())
            {
                return self.return_stopped().await;
            }

            // Update shared snapshot after state changes
            self.update_shared_snapshot().await;
        }

        let overflow = overflow_rx.borrow().clone();
        if let Some(err) = overflow {
            return Err(err);
        }
        Ok(())
    }

    /// Start a managed agent for a wake request, or refuse it (#737). A live
    /// instance is answered without creating another; an escalated agent and
    /// one waiting for a restart are refused; a wake-started instance starts a
    /// fresh lineage at attempt 1 because it is a new piece of work.
    async fn answer_wake_request(&mut self, request: WakeRequest) {
        let name = request.agent_name;
        let reply = request.reply;
        if self.degraded_agents.contains(&name) {
            let _ = reply.send(Err(WakeError::Escalated));
            return;
        }
        if self.pending_restarts.contains_key(&name) {
            let _ = reply.send(Err(WakeError::Restarting));
            return;
        }
        if let Some(agent) = self.agents.get(&name) {
            if agent.ended || agent.handle.is_finished() {
                let _ = reply.send(Err(WakeError::Restarting));
            } else {
                let _ = reply.send(Ok(WakeReply::AlreadyLive));
            }
            return;
        }
        if !self.blueprints.contains_key(&name) {
            let _ = reply.send(Err(WakeError::Stopped));
            return;
        }
        let previous = self.lineage.remove(&name);
        // Only a wake is limited: a restart replaces an agent that already
        // counted, and refusing it would end the warden.
        let outcome = match self.spawn_within(&name, self.max_agents).await {
            Ok(SpawnedAgent {
                handle, bus_guard, ..
            }) => {
                self.warden.forget_agent_failures(&name);
                self.consecutive_failures.remove(&name);
                Ok(WakeReply::Started(handle, bus_guard))
            }
            Err(err) => {
                // Nothing started, so nothing is forgotten.
                if let Some(previous) = previous {
                    self.lineage.insert(name, previous);
                }
                Err(match err {
                    RuntimeError::MaxAgents(max) => WakeError::MaxAgents(max),
                    err if Self::is_stop_refusal(&err) => WakeError::Stopped,
                    err if is_fatal_state_error(&err) => WakeError::Storage(err),
                    err => WakeError::Spawn(err.to_string()),
                })
            }
        };
        let _ = reply.send(outcome);
    }

    /// A refused spawn is the stop, not a failure, even with an open owner
    /// (a dropped start gate).
    fn is_stop_refusal(err: &RuntimeError) -> bool {
        matches!(err, RuntimeError::FlowError(message) if message == SPAWN_REFUSED)
    }

    /// A wrapped signal survives only when its origin is still the instance
    /// managed under the inner signal's name (#679). Unwrapped signals and
    /// signals whose origin is current pass through unchanged; a signal with
    /// no subject (shutdown, a nested wrapper) is dropped. Every drop is
    /// traced, so a signal that never reached a policy is visible (#679).
    fn origin_checked(&self, signal: AgentSignal) -> Option<AgentSignal> {
        let AgentSignal::From {
            origin,
            nudges,
            signal,
        } = signal
        else {
            return Some(signal);
        };
        let agent_name = signal.agent_name();
        let managed = agent_name.is_some_and(|name| self.blueprints.contains_key(name));
        let budget = matches!(*signal, AgentSignal::BudgetExceeded { .. });
        let current = if managed || budget {
            agent_name.and_then(|name| self.agents.get(name))
        } else {
            None
        };
        // A nudge answers what the instance reported about its turns; every
        // other failure sent before it still counts.
        let reports_turns = matches!(
            *signal,
            AgentSignal::Stuck { .. } | AgentSignal::Hallucination { .. }
        );
        if current.is_some_and(|instance| {
            instance.instance_id == origin && (nudges >= instance.nudges || !reports_turns)
        }) {
            return Some(*signal);
        }
        if let Some(tracer) = self.warden.tracer() {
            tracer.stale_signal_dropped(
                &self.warden.decl.name.node,
                agent_name,
                signal.failure_kind(),
                origin,
                current.map(|instance| instance.instance_id),
            );
        }
        None
    }

    /// Handle a failure signal: resolve policy, execute response, apply scope.
    async fn handle_signal(&mut self, signal: FailureSignal) -> Result<(), RuntimeError> {
        let agent_name = signal.agent_name.clone();
        if signal.failure_type != FailureType::Budget && !self.blueprints.contains_key(&agent_name)
        {
            return Ok(());
        }

        // Look up agent overrides
        let overrides = self
            .blueprints
            .get(&agent_name)
            .map(|bp| bp.decl.warden_override.as_slice())
            .unwrap_or(&[]);

        let now = self.timestamp_ms();
        // The subject is the lineage entry for this name (#680): the affected,
        // pre-intervention instance, still known after the completion path
        // already removed it from supervision.
        let action =
            self.warden
                .handle_failure_for(&signal, overrides, now, self.lineage.get(&agent_name));

        if let Some(action) = action {
            if action.failure_type == FailureType::Budget {
                return self.terminal_budget(action).await;
            }
            if self.warden.circuit_breaker_tripped(now) {
                return self.retry_limit_exceeded(action, now).await;
            }
            self.execute_action(action).await?;
        }

        Ok(())
    }

    /// Terminal budget stop (#602 decision 15): stop every agent in the group
    /// with the existing bounded stop, keep the degraded snapshot, and return
    /// the typed budget error. No restart or downgrade runs against an
    /// exhausted shared run budget.
    async fn terminal_budget(&mut self, action: WardAction) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();
        eprintln!(
            "[warden] BUDGET EXHAUSTED: warden '{}' terminal escalation for agent '{}'",
            self.warden.decl.name.node, agent_name,
        );
        let identity = self.lineage.get(&agent_name).cloned();
        self.publish_terminal_escalation(&action, identity.as_ref())
            .await;
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let stopped = self.stop_agents_terminal(&names, "budget").await;
        for name in names {
            self.degraded_agents.insert(name);
        }
        self.degraded_agents.insert(agent_name);
        self.trace_supervision_tree();
        self.update_shared_snapshot().await;

        let Some(tracker) = self
            .run_record
            .as_ref()
            .and_then(|record| record.cost_tracker.as_ref())
        else {
            return Err(merge_stopped_error(
                RuntimeError::BudgetExceeded {
                    spent: 0.0,
                    budget: 0.0,
                },
                stopped,
            ));
        };
        let base = match tracker.check_exhausted() {
            Err(crate::llm::cost_tracker::BudgetError::Exceeded { spent, budget }) => {
                RuntimeError::BudgetExceeded { spent, budget }
            }
            Ok(()) => RuntimeError::BudgetExceeded {
                spent: tracker.summary().total_cost_usd,
                budget: tracker.summary().budget_usd.unwrap_or(0.0),
            },
        };
        Err(merge_stopped_error(base, stopped))
    }

    /// Terminal `max_retries ... then escalate`: stop the whole supervision
    /// group, keep the tripped snapshot, and return the retry-limit error.
    async fn retry_limit_exceeded(
        &mut self,
        action: WardAction,
        now_ms: u64,
    ) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();
        eprintln!(
            "[warden] CIRCUIT BREAKER: warden '{}' tripped — terminal escalation for agent '{}'",
            self.warden.decl.name.node, agent_name,
        );
        self.terminal_circuit_breaker = true;
        let identity = self.lineage.get(&agent_name).cloned();
        self.publish_terminal_escalation(&action, identity.as_ref())
            .await;
        let names: Vec<String> = self.agents.keys().cloned().collect();
        let stopped = self.stop_agents_terminal(&names, "retry-limit").await;
        for name in names {
            self.degraded_agents.insert(name);
        }
        self.degraded_agents.insert(agent_name.clone());
        self.trace_supervision_tree();
        self.update_shared_snapshot().await;

        let (retries, window) = match self.warden.decl.max_retries.as_ref() {
            Some(mr) => {
                let window = &mr.node.window.node;
                let retries = self
                    .warden
                    .retry_tracker
                    .group_count_in_window(now_ms, duration_to_ms(window));
                (retries, duration_label(window))
            }
            None => (0, String::new()),
        };
        let base = RuntimeError::RetryLimitExceeded {
            warden: self.warden.decl.name.node.clone(),
            agent: agent_name,
            retries,
            window,
        };
        Err(merge_stopped_error(base, stopped))
    }

    /// Execute a WardAction: nudge/restart/replace/escalate + scope. A
    /// `Nudge` on a running instance only hints it; every other response
    /// restarts. A restart-like response stops the agent at once; when its backoff
    /// pause is non-zero the respawn (and its scope) waits in
    /// `pending_restarts` for the `run` loop, so stops, other agents and
    /// signals are still handled during the pause (#880).
    async fn execute_action(&mut self, action: WardAction) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();

        match action.response {
            WardResponse::Nudge => {
                // A hint, not a restart: the instance stays, with its memory
                // and attempt number. Only an ended instance (or one whose
                // exit is being handled) has nothing to send a hint to, so
                // only then does a nudge restart, with the usual pause.
                let running = self
                    .agents
                    .get(&agent_name)
                    .filter(|agent| !agent.ended && !agent.handle.is_finished())
                    .map(|agent| agent.instance_id);
                if let Some(instance_id) = running {
                    if self.nudge_instance(&agent_name, instance_id).await {
                        let targets = self.scope_targets(&agent_name, action.scope);
                        for (name, instance_id) in targets {
                            let _ = self.nudge_instance(&name, instance_id).await;
                        }
                        return Ok(());
                    }
                }
                self.restart_like(action).await
            }
            WardResponse::Downgrade | WardResponse::Restart | WardResponse::Replace => {
                self.restart_like(action).await
            }
            WardResponse::Escalate => {
                self.pending_restarts.remove(&agent_name);
                // Graceful degradation: stop the agent but continue running.
                // The wiki serves deterministic endpoints while the agent is degraded.
                let identity = self.lineage.get(&agent_name).cloned();
                if let Some(err) = self.stop_agent(&agent_name).await {
                    return self.terminal_error(err).await;
                }
                self.degraded_agents.insert(agent_name.clone());

                eprintln!(
                    "[warden] ESCALATED: warden '{}' escalated agent '{}' \
                     (failure: {:?}, retries: {}). Agent removed from supervision.",
                    action.warden_name, agent_name, action.failure_type, action.retry_count
                );

                self.publish_escalation(&action, identity.as_ref(), false)
                    .await;
                self.trace_supervision_tree();
                Ok(()) // Continue running — do not crash the runtime
            }
        }
    }

    /// Deliver a `nudge` hint to one running instance through its shared
    /// context: flag its next `reason` prompt and clear its turn history.
    /// Raises the context's and the managed instance's nudge count together
    /// under the context lock, so a signal sent before the nudge carries an
    /// older count and is dropped.
    /// `false` when no live, running instance with a context is registered
    /// under `instance_id`, so the caller restarts instead.
    async fn nudge_instance(&mut self, name: &str, instance_id: Uuid) -> bool {
        let context = {
            let registry = self.instance_registry.read().await;
            registry
                .find_by_name(name)
                .into_iter()
                .find(|instance| instance.instance_id == instance_id)
                .filter(|instance| instance.process_state() == ProcessState::Running)
                .and_then(|instance| instance.context)
        };
        let Some(context) = context else {
            return false;
        };
        let Some(agent) = self.agents.get_mut(name) else {
            return false;
        };
        if agent.instance_id != instance_id {
            return false;
        }
        let mut ctx = context.lock().unwrap_or_else(|e| e.into_inner());
        ctx.nudge();
        agent.nudges = ctx.nudges;
        true
    }

    /// Stop the failing agent and respawn it (with its scope) now, or after
    /// the backoff pause. `Downgrade`, `Restart` and `Replace` always take
    /// this path; a `Nudge` takes it only when the instance has ended.
    async fn restart_like(&mut self, action: WardAction) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();
        let delay = self.backoff_delay(&agent_name);
        if let Some(err) = self.stop_agent(&agent_name).await {
            self.pending_restarts.remove(&agent_name);
            return self.terminal_error(err).await;
        }
        let scope_targets = self.scope_targets(&agent_name, action.scope);
        if delay.is_zero() {
            self.restart_now(action, scope_targets).await
        } else {
            self.pending_restarts.insert(
                agent_name,
                PendingRestart {
                    action,
                    due: tokio::time::Instant::now() + delay,
                    scope_targets,
                },
            );
            self.update_shared_snapshot().await;
            Ok(())
        }
    }

    /// Respawn the failing agent and its scope, then announce the restarts.
    /// The failing agent has already been stopped (at the failure for a
    /// deferred restart, just now for an immediate one); `WardenRestarted`
    /// is published here, when the restart happens, not when it is decided.
    async fn restart_now(
        &mut self,
        action: WardAction,
        scope_targets: Vec<(String, Uuid)>,
    ) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();
        let mut restarts = Vec::new();
        if self.blueprints.contains_key(&agent_name) {
            match self.spawn_one(&agent_name).await {
                Ok(spawned) => restarts.push(RestartRecord {
                    agent_name: agent_name.clone(),
                    identity: spawned.into_identity(),
                    cause: action.failure_type.as_str(),
                    retry_count: action.retry_count,
                }),
                Err(err) if Self::is_stop_refusal(&err) => return Ok(()),
                Err(err) if is_fatal_state_error(&err) => {
                    return self.terminal_error(err).await;
                }
                Err(err) => return Err(err),
            }
        }
        if let Err(err) = self.apply_scope(scope_targets, &mut restarts).await {
            if !is_fatal_state_error(&err) {
                self.publish_restarts(&restarts).await;
            }
            return Err(err);
        }
        self.publish_restarts(&restarts).await;
        Ok(())
    }

    /// Run a restart whose backoff pause has expired, if it is still pending
    /// and the agent is still supervised.
    async fn execute_due_restart(&mut self, name: &str) -> Result<(), RuntimeError> {
        let Some(pending) = self.pending_restarts.remove(name) else {
            return Ok(());
        };
        if !self.blueprints.contains_key(name) {
            return Ok(());
        }
        self.restart_now(pending.action, pending.scope_targets)
            .await
    }

    /// The supervised agents a scope restart covers, other than the failing
    /// agent, as their current instance ids in deterministic order. `This`
    /// covers none.
    fn scope_targets(&self, failing_agent: &str, scope: WardScope) -> Vec<(String, Uuid)> {
        match scope {
            WardScope::This => Vec::new(),
            WardScope::Downstream | WardScope::All => {
                // v1: downstream treated as all
                let mut targets: Vec<(String, Uuid)> = self
                    .agents
                    .iter()
                    .filter(|(name, _)| {
                        name.as_str() != failing_agent && self.blueprints.contains_key(*name)
                    })
                    .map(|(name, agent)| (name.clone(), agent.instance_id))
                    .collect();
                targets.sort_by(|a, b| a.0.cmp(&b.0));
                targets
            }
        }
    }

    /// The backoff pause for the next restart of `agent_name`: the first
    /// consecutive failure is immediate, then 100 ms doubling up to
    /// `BACKOFF_MAX`. A current instance that ran for `BACKOFF_RESET_AFTER`
    /// without a failure restarts the streak from the beginning.
    fn backoff_delay(&mut self, agent_name: &str) -> Duration {
        if let Some(since) = self.running_since.get(agent_name) {
            if since.elapsed() >= BACKOFF_RESET_AFTER {
                self.consecutive_failures.remove(agent_name);
            }
        }
        let count = self
            .consecutive_failures
            .entry(agent_name.to_string())
            .or_insert(0);
        *count += 1;
        backoff_for(*count)
    }

    /// Adopt a running agent into warden supervision.
    pub fn adopt(&mut self, name: &str, blueprint: AgentBlueprint) {
        self.warden.adopt(name);
        self.blueprints.insert(name.to_string(), blueprint);
    }

    /// Release an agent from warden supervision (does NOT stop the agent).
    pub fn release(&mut self, name: &str) {
        self.warden.release(name);
        self.blueprints.remove(name);
        // The next spawn of this name is a fresh first instance (#680 review):
        // a released name can be adopted again later, and a replacement must
        // name an instance that actually preceded it.
        self.lineage.remove(name);
        // Releasing cancels a restart still waiting out its pause (#880).
        self.pending_restarts.remove(name);
        self.consecutive_failures.remove(name);
        self.running_since.remove(name);
    }

    /// Restart the scope targets captured at the failure, as far as the
    /// captured instance is still running. Any other sibling is left alone:
    /// one that has ended is the `run` loop's to reap, which applies the
    /// sibling's own policy if it crashed. Only its fatal state error counts
    /// here already, so that nothing restarts after it.
    async fn apply_scope(
        &mut self,
        other_targets: Vec<(String, Uuid)>,
        restarts: &mut Vec<RestartRecord>,
    ) -> Result<(), RuntimeError> {
        let mut other_names = Vec::new();
        for (name, instance_id) in other_targets {
            // Released siblings keep running without a blueprint.
            if !self.blueprints.contains_key(&name) {
                continue;
            }
            let Some(agent) = self.agents.get_mut(&name) else {
                continue;
            };
            if agent.instance_id != instance_id {
                continue;
            }
            if !agent.ended && !agent.handle.is_finished() {
                other_names.push(name);
                continue;
            }
            let result = (&mut agent.handle)
                .await
                .unwrap_or_else(|e| Err(RuntimeError::FlowError(format!("panic: {e}"))));
            match result {
                Err(err) if is_fatal_state_error(&err) => {
                    self.agents.remove(&name);
                    self.forget_finished_instance(&instance_id).await;
                    return self.terminal_error(err).await;
                }
                // A fresh handle with the same result for the loop.
                result => {
                    agent.handle = tokio::spawn(async move { result });
                    agent.ended = true;
                }
            }
        }
        if let Some(err) = self.stop_agents(&other_names).await {
            return self.terminal_error(err).await;
        }
        for name in other_names {
            match self.spawn_one(&name).await {
                Ok(spawned) => restarts.push(RestartRecord {
                    agent_name: name,
                    identity: spawned.into_identity(),
                    cause: "scope",
                    retry_count: 0,
                }),
                Err(err) if Self::is_stop_refusal(&err) => return Ok(()),
                Err(err) if is_fatal_state_error(&err) => {
                    return self.terminal_error(err).await;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

/// Poll all managed agents, returning the first one that completes.
/// This is a helper for use in `tokio::select!`.
async fn poll_agents(
    agents: &mut HashMap<String, ManagedAgent>,
    signal_tx: &mpsc::Sender<AgentSignal>,
) -> (
    String,
    Uuid,
    Result<Result<(), RuntimeError>, tokio::task::JoinError>,
) {
    // A clean exit waits while the signal channel holds messages, so a
    // successful recovery's `Stuck` is still handled; an error exit is reported
    // at once, before queued signals, which then become stale. Every scan polls
    // each pending handle once with the caller's waker; a waiting clean exit
    // gets a fresh handle with the same result and stays in the map so
    // `origin_checked` still sees the instance.
    poll_fn(|cx| {
        let mut ended = None;
        for (name, agent) in agents.iter_mut() {
            let Poll::Ready(result) = Pin::new(&mut agent.handle).poll(cx) else {
                continue;
            };
            if !matches!(&result, Ok(Ok(()))) {
                ended = Some((name.clone(), result));
                break;
            }
            // The result was read: a fresh handle keeps it for the next poll.
            agent.handle = tokio::spawn(async { Ok::<(), RuntimeError>(()) });
            agent.ended = true;
            if ended.is_none() {
                if signal_tx.capacity() == signal_tx.max_capacity() {
                    ended = Some((name.clone(), result));
                } else {
                    // The fresh handle was not polled with this waker; wake
                    // once while a clean exit waits so a reserved slot with no
                    // message cannot stall the warden. Idle agents never get
                    // here.
                    cx.waker().wake_by_ref();
                }
            }
        }
        let Some((name, result)) = ended else {
            return Poll::Pending;
        };
        let agent = agents.remove(&name).unwrap();
        Poll::Ready((name, agent.instance_id, result))
    })
    .await
}

/// Restart backoff (#880): the first restart is immediate, then the pause
/// doubles from 100 ms up to this cap.
const BACKOFF_MAX: Duration = Duration::from_secs(10);
/// An instance that runs this long without a failure restarts its backoff
/// streak from the beginning.
const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(10);

/// Backoff pause for the `consecutive`-th consecutive failure of one agent.
fn backoff_for(consecutive: u64) -> Duration {
    if consecutive <= 1 {
        return Duration::ZERO;
    }
    let shift = consecutive.saturating_sub(2).min(7);
    Duration::from_millis(100)
        .saturating_mul(1u32 << shift)
        .min(BACKOFF_MAX)
}

/// How long `stop_agent` waits for an aborted run loop to end. `abort()` only
/// takes effect at the task's next `.await`: a handler inside a synchronous
/// call (`file.read` on stalled storage) cannot be cancelled, and the warden
/// must not stop supervising every other agent for it.
const STOP_JOIN_LIMIT: Duration = Duration::from_secs(2);

/// Keep the terminal error that must end the run: a fatal state error wins
/// over budget, exit, retry-limit and inbox-overflow; otherwise the first
/// error in stop order stays (#904).
fn keep_terminal_error(current: Option<RuntimeError>, next: RuntimeError) -> Option<RuntimeError> {
    if !detached_terminal(&next) {
        return current;
    }
    match current {
        Some(existing) if is_fatal_state_error(&existing) || !is_fatal_state_error(&next) => {
            Some(existing)
        }
        _ => Some(next),
    }
}

/// Merge the terminal errors of stopped agents into the triggering error with
/// the same precedence as [`keep_terminal_error`] (#904).
fn merge_stopped_error(trigger: RuntimeError, stopped: Option<RuntimeError>) -> RuntimeError {
    match stopped {
        Some(stopped) if !is_fatal_state_error(&trigger) && is_fatal_state_error(&stopped) => {
            stopped
        }
        _ => trigger,
    }
}

/// A bus guard is only held across synchronous code, but the terminal stop must
/// never depend on it.
const TERMINAL_EVENT_BUS_LIMIT: Duration = Duration::from_millis(100);

/// Wait up to `limit` for an aborted task to finish. `true` when it ended in
/// time, `false` when it did not — the caller carries on either way.
#[cfg(test)]
async fn join_stopped(handle: JoinHandle<Result<(), RuntimeError>>, limit: Duration) -> bool {
    tokio::time::timeout(limit, handle).await.is_ok()
}

fn duration_label(d: &crate::ast::Duration) -> String {
    let suffix = match d.unit {
        DurationUnit::Seconds => "s",
        DurationUnit::Minutes => "m",
        DurationUnit::Hours => "h",
        DurationUnit::Days => "d",
    };
    format!("{}{}", d.value, suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Waker, Arc<CountingWaker>) {
        let counter = Arc::new(CountingWaker(AtomicUsize::new(0)));
        (Waker::from(counter.clone()), counter)
    }

    fn poll_once<F: Future>(future: Pin<&mut F>, waker: &Waker) -> std::task::Poll<F::Output> {
        future.poll(&mut Context::from_waker(waker))
    }

    async fn finished<T: Send + 'static>(value: T) -> JoinHandle<T> {
        let handle = tokio::spawn(async move { value });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        handle
    }

    /// #841: an idle supervised system registers wakers and sleeps instead of
    /// waking itself in a yield loop.
    #[tokio::test]
    async fn idle_warden_sleeps_without_self_waking() {
        let program = test_program(
            r#"event Ping
  n: Number

agent worker
  subscribe Ping
  on Ping(n: Number)
    say "ping"

warden boss
  manages [worker]
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let overflow_rx = runtime.event_bus().read().await.overflow_watch();
        runtime.set_overflow_rx(overflow_rx);
        runtime.spawn_all().await.expect("warden spawns its agent");
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = polls.clone();
        let warden = tokio::spawn(async move {
            let mut run = Box::pin(runtime.run());
            poll_fn(|cx| {
                counted.fetch_add(1, Ordering::SeqCst);
                run.as_mut().poll(cx)
            })
            .await
        });
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        let polls = polls.load(Ordering::SeqCst);
        assert!((1..10).contains(&polls), "idle warden polled {polls} times");
        assert!(!warden.is_finished(), "idle warden returned");
        warden.abort();
    }

    /// #841: a reserved signal slot with no message wakes the waiting clean end
    /// and the clean end returns after the slot is released.
    #[tokio::test]
    async fn reserved_signal_slot_does_not_stall_clean_end() {
        let program = test_program(ONE_MANAGED_AGENT);
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        insert_custom_agent(&mut runtime, "worker", finished(Ok(())).await);
        let tx = runtime.signal_sender();
        let permit = tx.reserve().await.expect("reserve a slot");
        let (waker, counter) = counting_waker();
        let mut run = Box::pin(runtime.run());
        let first = poll_once(run.as_mut(), &waker);
        assert!(first.is_pending(), "clean end returned early: {first:?}");
        assert!(
            counter.0.load(Ordering::SeqCst) > 0,
            "waiting clean end did not wake itself"
        );
        drop(permit);
        tokio::task::yield_now().await;
        let second = poll_once(run.as_mut(), &waker);
        assert!(
            matches!(second, std::task::Poll::Ready(Ok(()))),
            "clean end did not return after slot release: {second:?}"
        );
        drop(run);
        assert!(runtime.agents.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn join_stopped_times_out_on_an_uncancellable_task() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        // A synchronous call: `abort()` cannot interrupt it, so the join must
        // give up rather than block the caller until the latch is released.
        let handle = tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        });
        // Abort only once the task is inside the blocking call: aborting one
        // that has not been polled yet cancels it before the block begins and
        // would make this look cancellable.
        entered_rx.await.unwrap();
        handle.abort();

        let stopped = join_stopped(handle, Duration::from_millis(200)).await;

        assert!(
            !stopped,
            "a task blocked in a sync call reported as stopped"
        );
        let _ = release_tx.send(());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn join_stopped_reports_a_cancellable_task() {
        let handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        handle.abort();

        assert!(
            join_stopped(handle, Duration::from_secs(10)).await,
            "an aborted task blocked on an await never reported as stopped"
        );
    }

    const ONE_MANAGED_AGENT: &str = r#"warden boss
  manages [worker]

agent worker
  on start
    say "hello"
"#;

    /// Guards (#655): a terminal stop aborts each managed agent it drops, even
    /// one the run owner never tracked — `WardedRuntime` is public and
    /// `spawn_all()` may run before `set_run_owner()`, so the seal does not
    /// cover every agent. Fails without this change: the handle is only
    /// dropped, which detaches the task, so the agent keeps running.
    #[tokio::test]
    async fn a_terminal_stop_aborts_a_managed_agent_it_does_not_own() {
        let program = crate::parser::parse(ONE_MANAGED_AGENT).expect("test source must parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Warden(warden) => Some(warden.clone()),
                _ => None,
            })
            .expect("warden declaration");
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(crate::llm::providers::mock::MockProvider::new("mock")),
        );
        let mut runtime = WardedRuntime::new(decl, &program, Arc::new(providers), None);
        // The order this guards against: the agent exists before the owner, so
        // it is not one of the owner's tasks.
        runtime
            .spawn_all()
            .await
            .expect("the warden spawns its agent");

        // The agent's task is replaced by one whose cancellation this test can
        // observe; the map entry and the stop path stay the real ones.
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let mut managed = runtime.agents.remove("worker").expect("managed agent");
        managed.handle = tokio::spawn(async move {
            struct Report(tokio::sync::mpsc::UnboundedSender<()>);
            impl Drop for Report {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            let _report = Report(dropped_tx);
            let _ = polled_tx.send(());
            std::future::pending::<()>().await;
            Ok(())
        });
        runtime.agents.insert("worker".to_string(), managed);
        runtime.set_run_owner(RunOwner::new());
        // Aborting a task that has not been polled cancels it before the guard
        // exists, which would make this look like a stop that never aborted.
        polled_rx.await.expect("the agent task must be polled");

        let _ = runtime
            .stop_agents_terminal(&["worker".to_string()], "test")
            .await;

        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("the stop must abort the agent it dropped")
            .expect("the aborted task reports its drop");
    }

    /// Guards (#665): a panicked agent under a stopped owner is the stop,
    /// not a crash to handle. Fails without this change: `handle_signal`
    /// traces a `ward_action` for the panic and the sibling, whose handle
    /// the owner never tracked, keeps running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panic_under_a_stopped_owner_is_not_handled_and_aborts_the_rest() {
        let program = test_program(
            r#"agent panicker
  on start
    say "panicker"
agent sibling
  on start
    say "sibling"
warden boss
  manages [panicker, sibling]
  on crash: escalate, self
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let panicker = tokio::spawn(async move {
            let _ = release_rx.await;
            panic!("boom");
        });
        insert_custom_agent(&mut runtime, "panicker", panicker);
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let sibling = tokio::spawn(async move {
            struct Report(tokio::sync::mpsc::UnboundedSender<()>);
            impl Drop for Report {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            let _report = Report(dropped_tx);
            let _ = polled_tx.send(());
            std::future::pending::<Result<(), RuntimeError>>().await
        });
        insert_custom_agent(&mut runtime, "sibling", sibling);
        let owner = RunOwner::new();
        owner.seal();
        runtime.set_run_owner(owner);
        polled_rx.await.expect("the sibling task must be polled");
        let supervisor = tokio::spawn(async move { runtime.run().await });
        release_tx.send(()).expect("release the panicking agent");
        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(result.is_ok(), "panic under a stopped owner: {result:?}");
        assert!(
            tracer
                .captured_log()
                .iter()
                .all(|(name, v)| !(name == "ward_action" && v["failure_type"] == "Crash")),
            "a panic under a stopped owner must not be handled as a crash"
        );
        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("the early return must abort the sibling it dropped")
            .expect("the aborted sibling reports its drop");
    }

    /// Guards (#665): a refused spawn with an open owner ends supervision
    /// by stopping this warden's own agents, without sealing the owner.
    /// Fails without this change: the refusal takes `return_stopped`,
    /// which seals the owner the refusal was not about.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_refusal_with_an_open_owner_does_not_seal_it() {
        let program = test_program(
            r#"agent refuser
  on start
    say "refuser"
agent sibling
  on start
    say "sibling"
warden boss
  manages [refuser, sibling]
  on crash: escalate, self
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let refuser = tokio::spawn(async move { Err::<(), RuntimeError>(spawn_refused()) });
        insert_custom_agent(&mut runtime, "refuser", refuser);
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let sibling = tokio::spawn(async move {
            struct Report(tokio::sync::mpsc::UnboundedSender<()>);
            impl Drop for Report {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            let _report = Report(dropped_tx);
            let _ = polled_tx.send(());
            std::future::pending::<Result<(), RuntimeError>>().await
        });
        insert_custom_agent(&mut runtime, "sibling", sibling);
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        polled_rx.await.expect("the sibling task must be polled");

        let result = tokio::time::timeout(Duration::from_secs(5), runtime.run())
            .await
            .expect("supervisor did not return");
        assert!(result.is_ok(), "refusal with an open owner: {result:?}");
        assert!(
            !owner.is_stopped(),
            "a refusal with an open owner must not seal the owner"
        );
        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("the refusal must stop the sibling it dropped")
            .expect("the stopped sibling reports its drop");
    }

    /// Guards (#665): a signal received while the owner is stopped ends
    /// supervision without detaching the handles still supervised. Fails
    /// without this change: the early return drops the runtime, which
    /// detaches the sibling task instead of aborting it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopped_owner_signal_return_aborts_remaining_handles() {
        let program = test_program(
            r#"agent sibling
  on start
    say "sibling"
warden boss
  manages [sibling]
  on stuck: escalate, self
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let sibling = tokio::spawn(async move {
            struct Report(tokio::sync::mpsc::UnboundedSender<()>);
            impl Drop for Report {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            let _report = Report(dropped_tx);
            let _ = polled_tx.send(());
            std::future::pending::<Result<(), RuntimeError>>().await
        });
        insert_custom_agent(&mut runtime, "sibling", sibling);
        let owner = RunOwner::new();
        owner.seal();
        runtime.set_run_owner(owner);
        runtime
            .signal_sender()
            .send(AgentSignal::Stuck {
                agent_name: "sibling".to_string(),
            })
            .await
            .expect("queue the stale signal");
        polled_rx.await.expect("the sibling task must be polled");
        let supervisor = tokio::spawn(async move { runtime.run().await });
        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(result.is_ok(), "stopped-owner return: {result:?}");
        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("the early return must abort the sibling it dropped")
            .expect("the aborted sibling reports its drop");
    }

    /// A supplied overflow receiver lets the warden's first poll handle a
    /// recorded overflow while the test holds the bus write lock. Reading the
    /// receiver from the bus in `run()` would park that first poll on the lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_poll_with_supplied_receiver_handles_overflow_under_bus_write_lock() {
        use std::future::Future;

        let program = crate::parser::parse(
            r#"event Hold
  n: Number

warden boss
  manages [worker]

agent worker
  subscribe Hold
  on Hold(n: Number)
    say "{n}"
"#,
        )
        .expect("test source must parse");
        let warden_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Warden(warden) => Some(warden.clone()),
                _ => None,
            })
            .expect("warden declaration");
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(crate::llm::providers::mock::MockProvider::new("mock")),
        );
        let bus = EventBus::new_shared(None);
        let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let mut runtime = WardedRuntime::with_shared_infrastructure(
            warden_decl,
            &program,
            Arc::new(providers),
            None,
            bus.clone(),
            registry,
            None,
        );
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        runtime
            .spawn_all()
            .await
            .expect("the warden spawns its agent");
        assert_eq!(
            runtime.snapshot().managed_agents,
            vec!["worker".to_string()]
        );

        let overflow_rx = bus.read().await.overflow_watch();
        runtime.set_overflow_rx(overflow_rx);

        let payload = EventPayload {
            event_name: "Overflow".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields: HashMap::new(),
        };
        let (full_tx, _full_rx) = tokio::sync::mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Overflow", "full", None, full_tx.clone());
        full_tx
            .try_send(payload.clone())
            .expect("prefill full subscriber");

        let guard = bus.write().await;
        assert_eq!(guard.publish(&payload), 0, "second delivery overflows");
        assert!(
            guard.overflow_error().is_some(),
            "the overflow must be recorded on the bus"
        );
        let result = {
            let mut run = Box::pin(runtime.run());
            std::future::poll_fn(|cx| match run.as_mut().poll(cx) {
                std::task::Poll::Ready(result) => std::task::Poll::Ready(result),
                std::task::Poll::Pending => panic!(
                    "run() blocked on the bus write lock instead of using the supplied receiver"
                ),
            })
            .await
        };
        drop(guard);

        assert!(
            matches!(result, Err(RuntimeError::InboxOverflow { .. })),
            "first poll returned {result:?}"
        );
        assert!(owner.is_stopped(), "the overflow must seal the owner");
        assert!(
            runtime.snapshot().managed_agents.is_empty(),
            "the overflow must stop the managed agent"
        );
    }

    fn test_program(src: &str) -> Program {
        crate::parser::parse(src).expect("test source must parse")
    }

    fn test_warden_decl(program: &Program) -> WardenDecl {
        program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Warden(warden) => Some(warden.clone()),
                _ => None,
            })
            .expect("warden declaration")
    }

    fn test_providers() -> Arc<ProviderRegistry> {
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(crate::llm::providers::mock::MockProvider::new("mock")),
        );
        Arc::new(providers)
    }

    fn insert_custom_agent(
        runtime: &mut WardedRuntime,
        name: &str,
        handle: JoinHandle<Result<(), RuntimeError>>,
    ) {
        let blueprint = runtime
            .blueprints
            .get(name)
            .expect("blueprint for custom agent")
            .clone();
        runtime
            .lineage
            .insert(name.to_string(), AgentIdentity::new(name));
        runtime.agents.insert(
            name.to_string(),
            ManagedAgent {
                blueprint,
                handle,
                instance_id: Uuid::new_v4(),
                nudges: 0,
                ended: false,
            },
        );
    }

    async fn yield_until(mut condition: impl FnMut() -> bool, message: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !condition() {
            if tokio::time::Instant::now() >= deadline {
                panic!("{message}");
            }
            tokio::task::yield_now().await;
        }
    }

    fn said(tracer: &Tracer, text: &str) -> bool {
        tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "say" && value["text"].as_str() == Some(text))
    }

    fn said_count(tracer: &Tracer, text: &str) -> usize {
        tracer
            .captured_log()
            .iter()
            .filter(|(name, value)| name == "say" && value["text"].as_str() == Some(text))
            .count()
    }

    fn started_count(tracer: &Tracer, agent: &str) -> usize {
        tracer
            .captured_log()
            .iter()
            .filter(|(name, value)| name == "AgentStarted" && value["agent"] == agent)
            .count()
    }

    const ESCALATE_SOURCE: &str = r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
  on stuck: escalate, self
"#;

    /// #615 signal race: the warden handles the queued `Stuck` signal first,
    /// then the stopped task ends with a fatal state error. The escalate
    /// action must not degrade the agent or publish a non-terminal escalation;
    /// the error takes the terminal storage path.
    #[tokio::test]
    async fn signal_race_escalate_returns_storage_error_without_escalation_event() {
        let program = test_program(ESCALATE_SOURCE);
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let bus = runtime.event_bus().clone();
        let mut escalated_rx = bus.write().await.subscribe("WardenEscalated", "test", None);
        let signal_tx = runtime.signal_sender();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            signal_tx
                .send(AgentSignal::Stuck {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
            let _ = release_rx.await;
            let _ = done_tx.send(());
            Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:worker:memory".to_string(),
                message: "disk unavailable".to_string(),
            })
        });
        insert_custom_agent(&mut runtime, "worker", worker);
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        let registry = runtime.instance_registry().clone();
        let guard = registry.write().await;
        let supervisor = tokio::spawn(async move { runtime.run().await });

        yield_until(
            || {
                tracer
                    .captured_log()
                    .iter()
                    .any(|(name, v)| name == "ward_action" && v["failure_type"] == "Stuck")
            },
            "the warden did not handle the Stuck signal first",
        )
        .await;
        release_tx.send(()).unwrap();
        done_rx.await.unwrap();
        drop(guard);

        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(
            matches!(
                &result,
                Err(RuntimeError::Storage { key, .. }) if key == "agent:worker:memory"
            ),
            "expected the fatal storage error, got {result:?}"
        );
        assert!(owner.is_stopped(), "the terminal path must seal the owner");
        assert!(
            escalated_rx.try_recv().is_err(),
            "no escalation event may be published for a fatal state error"
        );
    }

    /// Only the state error is fatal here; an ordinary failure of the stopped
    /// task leaves the escalation policy unchanged.
    #[tokio::test]
    async fn signal_race_ordinary_error_keeps_escalation() {
        let program = test_program(ESCALATE_SOURCE);
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let bus = runtime.event_bus().clone();
        let mut escalated_rx = bus.write().await.subscribe("WardenEscalated", "test", None);
        let signal_tx = runtime.signal_sender();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            signal_tx
                .send(AgentSignal::Stuck {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
            let _ = release_rx.await;
            let _ = done_tx.send(());
            Err::<(), RuntimeError>(RuntimeError::LLMError("ordinary".to_string()))
        });
        insert_custom_agent(&mut runtime, "worker", worker);
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        let registry = runtime.instance_registry().clone();
        let guard = registry.write().await;
        let supervisor = tokio::spawn(async move { runtime.run().await });

        yield_until(
            || {
                tracer
                    .captured_log()
                    .iter()
                    .any(|(name, v)| name == "ward_action" && v["failure_type"] == "Stuck")
            },
            "the warden did not handle the Stuck signal first",
        )
        .await;
        release_tx.send(()).unwrap();
        done_rx.await.unwrap();
        drop(guard);

        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(
            result.is_ok(),
            "ordinary error changed the outcome: {result:?}"
        );
        assert!(
            escalated_rx.try_recv().is_ok(),
            "escalation event must still be published"
        );
    }

    /// An aborted task (cancelled join) changes nothing for the escalation.
    #[tokio::test]
    async fn signal_race_aborted_task_keeps_escalation() {
        let program = test_program(ESCALATE_SOURCE);
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let bus = runtime.event_bus().clone();
        let mut escalated_rx = bus.write().await.subscribe("WardenEscalated", "test", None);
        let signal_tx = runtime.signal_sender();
        let worker = tokio::spawn(async move {
            signal_tx
                .send(AgentSignal::Stuck {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
            std::future::pending::<Result<(), RuntimeError>>().await
        });
        insert_custom_agent(&mut runtime, "worker", worker);
        let result = tokio::time::timeout(Duration::from_secs(5), runtime.run())
            .await
            .expect("aborted task must not stall supervision");
        assert!(
            result.is_ok(),
            "aborted task changed the outcome: {result:?}"
        );
        assert!(
            escalated_rx.try_recv().is_ok(),
            "escalation event must still be published"
        );
    }

    /// #615 signal race for a single restart: the joined fatal state error
    /// takes the terminal path before any replacement is spawned or announced.
    #[tokio::test]
    async fn signal_race_single_restart_returns_storage_error_without_restart() {
        let program = test_program(
            r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
  on stuck: restart, self
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let bus = runtime.event_bus().clone();
        let mut restarted_rx = bus.write().await.subscribe("WardenRestarted", "test", None);
        let signal_tx = runtime.signal_sender();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            signal_tx
                .send(AgentSignal::Stuck {
                    agent_name: "worker".to_string(),
                })
                .await
                .unwrap();
            let _ = release_rx.await;
            let _ = done_tx.send(());
            Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:worker:memory".to_string(),
                message: "disk unavailable".to_string(),
            })
        });
        insert_custom_agent(&mut runtime, "worker", worker);
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        let registry = runtime.instance_registry().clone();
        let guard = registry.write().await;
        let supervisor = tokio::spawn(async move { runtime.run().await });

        yield_until(
            || {
                tracer
                    .captured_log()
                    .iter()
                    .any(|(name, v)| name == "ward_action" && v["failure_type"] == "Stuck")
            },
            "the warden did not handle the Stuck signal first",
        )
        .await;
        release_tx.send(()).unwrap();
        done_rx.await.unwrap();
        drop(guard);

        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(
            matches!(
                &result,
                Err(RuntimeError::Storage { key, .. }) if key == "agent:worker:memory"
            ),
            "expected the fatal storage error, got {result:?}"
        );
        assert!(
            restarted_rx.try_recv().is_err(),
            "no restart event may be published for a fatal state error"
        );
        assert_eq!(
            tracer
                .captured_log()
                .iter()
                .filter(|(name, v)| name == "say" && v["text"] == "worker")
                .count(),
            0,
            "the replacement must not start"
        );
    }

    /// #615 signal race for a group strategy: one group member ends with a
    /// fatal state error while another does not; the group stop reports it and
    /// the whole supervision group takes the terminal path.
    #[tokio::test]
    async fn signal_race_group_restart_returns_storage_error_from_finished_member() {
        let program = test_program(
            r#"agent a
  on start
    say "a"
agent b
  on start
    say "b"
agent c
  on start
    say "c"

warden boss
  manages [a, b, c]
  on stuck: restart, all
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        let bus = runtime.event_bus().clone();
        let mut restarted_rx = bus.write().await.subscribe("WardenRestarted", "test", None);
        let mut escalated_rx = bus.write().await.subscribe("WardenEscalated", "test", None);
        let signal_tx = runtime.signal_sender();
        let (release_a_tx, release_a_rx) = tokio::sync::oneshot::channel();
        let (done_a_tx, done_a_rx) = tokio::sync::oneshot::channel();
        let (release_b_tx, release_b_rx) = tokio::sync::oneshot::channel();
        let (done_b_tx, done_b_rx) = tokio::sync::oneshot::channel();
        let (release_c_tx, release_c_rx) = tokio::sync::oneshot::channel();
        let (done_c_tx, done_c_rx) = tokio::sync::oneshot::channel();
        let a = tokio::spawn(async move {
            signal_tx
                .send(AgentSignal::Stuck {
                    agent_name: "a".to_string(),
                })
                .await
                .unwrap();
            let _ = release_a_rx.await;
            let _ = done_a_tx.send(());
            Ok::<(), RuntimeError>(())
        });
        let b = tokio::spawn(async move {
            let _ = release_b_rx.await;
            let _ = done_b_tx.send(());
            Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:b:memory".to_string(),
                message: "disk unavailable".to_string(),
            })
        });
        let c = tokio::spawn(async move {
            let _ = release_c_rx.await;
            let _ = done_c_tx.send(());
            Ok::<(), RuntimeError>(())
        });
        insert_custom_agent(&mut runtime, "a", a);
        insert_custom_agent(&mut runtime, "b", b);
        insert_custom_agent(&mut runtime, "c", c);
        let owner = RunOwner::new();
        runtime.set_run_owner(owner.clone());
        let registry = runtime.instance_registry().clone();
        let guard = registry.write().await;
        let supervisor = tokio::spawn(async move { runtime.run().await });

        yield_until(
            || {
                tracer
                    .captured_log()
                    .iter()
                    .any(|(name, v)| name == "ward_action" && v["failure_type"] == "Stuck")
            },
            "the warden did not handle the Stuck signal first",
        )
        .await;
        release_a_tx.send(()).unwrap();
        release_b_tx.send(()).unwrap();
        release_c_tx.send(()).unwrap();
        done_a_rx.await.unwrap();
        done_b_rx.await.unwrap();
        done_c_rx.await.unwrap();
        drop(guard);

        let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("supervisor did not return")
            .expect("supervisor join");
        assert!(
            matches!(
                &result,
                Err(RuntimeError::Storage { key, .. }) if key == "agent:b:memory"
            ),
            "expected the group member's fatal storage error, got {result:?}"
        );
        assert!(owner.is_stopped(), "the terminal path must seal the owner");
        assert!(
            restarted_rx.try_recv().is_err(),
            "no restart event may be published for a fatal state error"
        );
        assert!(
            escalated_rx.try_recv().is_err(),
            "no escalation event may be published for a fatal state error"
        );
    }

    /// #615 startup: a damaged stored value fails before subscription,
    /// registration or `on start`.
    #[tokio::test]
    async fn damaged_stored_value_at_warden_start_fails_before_on_start() {
        let program = test_program(
            r#"event Trigger
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Trigger
  on Trigger(n: Number)
    say "triggered"
  on start
    say "started"

warden boss
  manages [worker]
"#,
        );
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            crate::runtime::storage::ForgeStorage::open(&temp.path().join("store.redb"))
                .expect("open storage"),
        );
        storage
            .store("agent:worker:memory", "{ definitely not memory json")
            .unwrap();
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        runtime.set_storage(storage);

        let err = runtime
            .spawn_all()
            .await
            .expect_err("damaged stored value must fail the warden start");
        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == "agent:worker:memory"),
            "expected storage error naming the key, got {err:?}"
        );
        assert!(err.to_string().contains("agent:worker:memory"));
        assert_eq!(said_count(&tracer, "started"), 0, "on start must not run");
        assert!(
            tracer
                .captured_log()
                .iter()
                .all(|(name, _)| name != "AgentStarted"),
            "the agent must not start"
        );
        assert_eq!(runtime.instance_registry().read().await.len(), 0);
        assert_eq!(
            runtime.event_bus().read().await.subscriber_count("Trigger"),
            0
        );
        assert!(runtime.snapshot().managed_agents.is_empty());
    }

    /// #615 startup: the live-state claim is taken before stored state is read.
    #[tokio::test]
    async fn warden_start_rejects_a_held_live_state_claim_before_registering() {
        let program = test_program(
            r#"event Trigger
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Trigger
  on Trigger(n: Number)
    say "triggered"
  on start
    say "started"

warden boss
  manages [worker]
"#,
        );
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            crate::runtime::storage::ForgeStorage::open(&temp.path().join("store.redb"))
                .expect("open storage"),
        );
        let claim = crate::runtime::agent::LiveStateClaim::acquire(storage.clone(), "worker")
            .expect("live claim");
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        runtime.set_storage(storage);

        let err = runtime
            .spawn_all()
            .await
            .expect_err("a held live claim must fail the warden start");
        assert!(
            matches!(&err, RuntimeError::DuplicateAgentState { agent } if agent == "worker"),
            "expected duplicate-state error, got {err:?}"
        );
        assert_eq!(said_count(&tracer, "started"), 0);
        assert_eq!(runtime.instance_registry().read().await.len(), 0);
        assert_eq!(
            runtime.event_bus().read().await.subscriber_count("Trigger"),
            0
        );
        drop(claim);
    }

    /// #615 restart: a damaged stored value ends supervision through the
    /// terminal path instead of counting as another failed attempt.
    #[tokio::test]
    async fn damaged_stored_value_at_restart_ends_supervision_without_second_start() {
        let program = test_program(
            r#"event Never
  n: Number

agent worker
  memory persistent
    note: Text
  subscribe Never
  on start
    say "started"
  on Never(n: Number)
    say "never"

warden boss
  manages [worker]
  on crash: restart, self
"#,
        );
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            crate::runtime::storage::ForgeStorage::open(&temp.path().join("store.redb"))
                .expect("open storage"),
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        runtime.set_storage(storage.clone());
        let bus = runtime.event_bus().clone();
        let mut restarted_rx = bus.write().await.subscribe("WardenRestarted", "test", None);
        runtime.spawn_all().await.unwrap();
        yield_until(
            || said(&tracer, "started"),
            "the first instance never ran on start",
        )
        .await;
        storage
            .store("agent:worker:memory", "{ definitely not memory json")
            .unwrap();

        let result = runtime
            .handle_signal(FailureSignal {
                agent_name: "worker".to_string(),
                failure_type: FailureType::Crash,
                detail: "crash".to_string(),
            })
            .await;
        let err = result.expect_err("damaged stored value on restart must end supervision");
        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == "agent:worker:memory"),
            "expected storage error naming the key, got {err:?}"
        );
        assert_eq!(
            said_count(&tracer, "started"),
            1,
            "the replacement must not run on start"
        );
        assert!(
            restarted_rx.try_recv().is_err(),
            "a fatal state error is not a restart"
        );
        assert_eq!(runtime.instance_registry().read().await.len(), 0);
        assert_eq!(
            runtime.event_bus().read().await.subscriber_count("Never"),
            0
        );
        assert!(runtime.snapshot().managed_agents.is_empty());
    }

    /// #615 system startup: a fatal startup error in one warded agent keeps
    /// every agent's `on start` from running and leaves nothing registered or
    /// subscribed.
    #[tokio::test]
    async fn system_startup_with_fatal_warded_error_runs_no_on_start() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("damaged_store");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join("knowledge.json"), b"[{\"id\":\"partial\"").unwrap();
        let store_arg = store_dir.to_string_lossy().replace('\\', "/");
        let program = test_program(&format!(
            r#"event Kick
  n: Number

agent starter
  subscribe Kick
  on start
    say "starter-ran"
  on Kick(n: Number)
    say "kick"

agent worker
  knowledge store: "{store_arg}"
  subscribe Kick
  on start
    say "worker-ran"
  on Kick(n: Number)
    say "kick"

warden boss
  manages [worker]

system partial
  use
    w: worker
    s: starter
"#
        ));
        let system_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::System(system) => Some(system.clone()),
                _ => None,
            })
            .expect("system declaration");
        let tracer = Tracer::with_capture();
        let system = crate::runtime::system::SystemRuntime::new(
            &system_decl,
            &program,
            test_providers(),
            Some(tracer.clone()),
            None,
        )
        .expect("system runtime");
        let registry = system.instance_registry().clone();
        let bus = system.event_bus().clone();

        let err = system
            .start()
            .await
            .expect_err("the fatal warded startup error must fail the system");
        assert!(
            matches!(&err, RuntimeError::Storage { .. }),
            "expected storage error, got {err:?}"
        );
        assert!(
            err.to_string().contains("knowledge.json"),
            "error must name the damaged store: {err}"
        );
        assert_eq!(said_count(&tracer, "starter-ran"), 0);
        assert_eq!(said_count(&tracer, "worker-ran"), 0);
        assert!(
            tracer
                .captured_log()
                .iter()
                .all(|(name, _)| name != "AgentStarted"),
            "no agent may start when the warded startup error is fatal"
        );
        assert_eq!(registry.read().await.len(), 0);
        assert_eq!(bus.read().await.subscriber_count("Kick"), 0);
    }

    /// #615: when `spawn_all` fails on a later agent, every agent this call
    /// started is stopped and cleaned up, regardless of `HashMap` order.
    #[tokio::test]
    async fn spawn_all_error_stops_started_agents_and_releases_their_claims() {
        let program = test_program(
            r#"event Ping
  n: Number

agent alpha
  memory persistent
    note: Text
  subscribe Ping
  on Ping(n: Number)
    say "ping"
  on start
    say "alpha-started"

agent beta
  memory persistent
    note: Text
  subscribe Ping
  on Ping(n: Number)
    say "ping"
  on start
    say "beta-started"

warden boss
  manages [alpha, beta]
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let order: Vec<String> = runtime.blueprints.keys().cloned().collect();
        assert_eq!(order.len(), 2, "the warden must manage both agents");
        let first = order[0].clone();
        let second = order[1].clone();
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            crate::runtime::storage::ForgeStorage::open(&temp.path().join("store.redb"))
                .expect("open storage"),
        );
        let damaged_key = format!("agent:{second}:memory");
        storage
            .store(&damaged_key, "{ definitely not memory json")
            .unwrap();
        runtime.set_storage(storage.clone());

        let err = runtime
            .spawn_all()
            .await
            .expect_err("the damaged agent must fail spawn_all");
        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == &damaged_key),
            "expected storage error naming the key, got {err:?}"
        );
        assert_eq!(runtime.instance_registry().read().await.len(), 0);
        assert_eq!(runtime.event_bus().read().await.subscriber_count("Ping"), 0);
        assert!(runtime.snapshot().managed_agents.is_empty());
        let first_claim = crate::runtime::agent::LiveStateClaim::acquire(storage.clone(), &first)
            .expect("the first agent's live claim must be released");
        let second_claim = crate::runtime::agent::LiveStateClaim::acquire(storage.clone(), &second)
            .expect("the second agent's live claim must be released");
        drop(first_claim);
        drop(second_claim);
    }

    /// #615: the group stop shares one deadline and still reads a finished
    /// handle's result after an earlier handle held the stop past the limit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_agents_reads_finished_storage_error_after_another_times_out() {
        let program = test_program(
            r#"agent blocked
  on start
    say "blocked"
agent failed
  on start
    say "failed"

warden boss
  manages [blocked, failed]
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked = tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok::<(), RuntimeError>(())
        });
        insert_custom_agent(&mut runtime, "blocked", blocked);
        let failed = tokio::spawn(async {
            Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:failed:memory".to_string(),
                message: "disk unavailable".to_string(),
            })
        });
        while !failed.is_finished() {
            tokio::task::yield_now().await;
        }
        insert_custom_agent(&mut runtime, "failed", failed);
        entered_rx.await.unwrap();

        let start = Instant::now();
        let fatal = runtime
            .stop_agents(&["blocked".to_string(), "failed".to_string()])
            .await;
        let elapsed = start.elapsed();
        let _ = release_tx.send(());
        assert!(
            elapsed >= STOP_JOIN_LIMIT,
            "the stop limit must have expired, elapsed {elapsed:?}"
        );
        assert!(
            matches!(fatal, Some(RuntimeError::Storage { ref key, .. }) if key == "agent:failed:memory"),
            "expected the finished member's storage error, got {fatal:?}"
        );
    }

    /// #904: a budget, exit or retry-limit error of a stopped agent is not
    /// lost just because it is not a fatal state error.
    #[tokio::test]
    async fn stop_agents_retains_budget_exit_and_retry_limit_errors() {
        let program = test_program(
            r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
"#,
        );
        let cases = [
            RuntimeError::BudgetExceeded {
                spent: 2.0,
                budget: 1.0,
            },
            RuntimeError::Exit(3),
            RuntimeError::RetryLimitExceeded {
                warden: "boss".to_string(),
                agent: "worker".to_string(),
                retries: 3,
                window: "60s".to_string(),
            },
        ];
        for expected in cases {
            let mut runtime =
                WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
            let worker = finished(Err::<(), RuntimeError>(expected.clone())).await;
            insert_custom_agent(&mut runtime, "worker", worker);
            let got = runtime.stop_agents(&["worker".to_string()]).await;
            assert!(
                matches!((&got, &expected), (Some(a), b) if std::mem::discriminant(a) == std::mem::discriminant(b)),
                "expected {expected:?}, got {got:?}"
            );
        }
    }

    /// #904: a storage error keeps precedence over a budget, exit or
    /// retry-limit error of another stopped agent, whatever the stop order.
    #[tokio::test]
    async fn stop_agents_keeps_storage_error_over_budget_error() {
        let program = test_program(
            r#"agent budget
  on start
    say "budget"
agent storage
  on start
    say "storage"

warden boss
  manages [budget, storage]
"#,
        );
        for order in [["budget", "storage"], ["storage", "budget"]] {
            let mut runtime =
                WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
            let budget = finished(Err::<(), RuntimeError>(RuntimeError::BudgetExceeded {
                spent: 2.0,
                budget: 1.0,
            }))
            .await;
            let storage = finished(Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:storage:memory".to_string(),
                message: "disk unavailable".to_string(),
            }))
            .await;
            insert_custom_agent(&mut runtime, "budget", budget);
            insert_custom_agent(&mut runtime, "storage", storage);
            let names: Vec<String> = order.iter().map(|name| name.to_string()).collect();
            let got = runtime.stop_agents(&names).await;
            assert!(
                matches!(
                    got,
                    Some(RuntimeError::Storage { ref key, .. }) if key == "agent:storage:memory"
                ),
                "storage error must win for order {order:?}, got {got:?}"
            );
        }
    }

    /// #904: a terminal stop keeps a fatal state error from an agent it stops
    /// over the triggering exit, with and without a system owner; a
    /// non-fatal stopped error does not replace the trigger.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_stop_merges_stopped_agent_error_with_trigger() {
        let program = test_program(
            r#"agent trigger
  on start
    say "trigger"
agent other
  on start
    say "other"

warden boss
  manages [trigger, other]
"#,
        );
        let storage_error = || RuntimeError::Storage {
            key: "agent:other:memory".to_string(),
            message: "disk unavailable".to_string(),
        };
        for with_owner in [false, true] {
            for (trigger, stopped, expected) in [
                (RuntimeError::Exit(1), storage_error(), "storage"),
                (storage_error(), RuntimeError::Exit(1), "storage"),
                (
                    RuntimeError::Exit(1),
                    RuntimeError::BudgetExceeded {
                        spent: 2.0,
                        budget: 1.0,
                    },
                    "exit",
                ),
            ] {
                let mut runtime = WardedRuntime::new(
                    test_warden_decl(&program),
                    &program,
                    test_providers(),
                    None,
                );
                if with_owner {
                    runtime.set_run_owner(RunOwner::new());
                }
                let other = finished(Err::<(), RuntimeError>(stopped)).await;
                insert_custom_agent(&mut runtime, "other", other);
                let err = runtime
                    .terminal_error(trigger)
                    .await
                    .expect_err("a terminal stop must return an error");
                let actual = match &err {
                    RuntimeError::Storage { .. } => "storage",
                    RuntimeError::Exit(_) => "exit",
                    _ => "other",
                };
                assert_eq!(
                    actual, expected,
                    "with_owner={with_owner}: expected {expected}, got {err:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warded_agent_depth_error_names_file_and_local_line() {
        // First file with a few lines, an empty file in between, then the
        // recursive `f` in lib.forge: the depth error must name lib.forge
        // and its own line, not a byte range into joined text.
        let sources: [(&str, &str); 3] = [
            (
                "entry.forge",
                "warden boss\n  manages [worker]\n\nagent worker\n  on start\n    x = f(600)\n    say x\n",
            ),
            ("empty.forge", ""),
            (
                "lib.forge",
                "pure f\n  needs n: Number\n  gives Number\n  do\n    if n == 0\n      give 0\n    give 1 + f(n - 1)\n",
            ),
        ];
        let program = crate::compose::parse_and_merge_sources(&sources).expect("must merge");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Warden(warden) => Some(warden.clone()),
                _ => None,
            })
            .expect("warden declaration");
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(crate::llm::providers::mock::MockProvider::new("mock")),
        );
        let mut runtime = WardedRuntime::new(decl, &program, Arc::new(providers), None);
        runtime
            .blueprints
            .get_mut("worker")
            .expect("blueprint")
            .source = Some(Arc::from(
            sources
                .iter()
                .map(|(name, text)| (Arc::from(*name), Arc::from(*text)))
                .collect::<Vec<_>>(),
        ));
        runtime.spawn_all().await.expect("warden spawns its agent");
        let mut managed = runtime.agents.remove("worker").expect("managed agent");
        let err = tokio::time::timeout(Duration::from_secs(10), &mut managed.handle)
            .await
            .expect("agent must finish")
            .expect("agent task must join")
            .expect_err("handler must hit the depth limit");
        match err {
            RuntimeError::CallDepthExceeded {
                function, location, ..
            } => {
                assert_eq!(function, "f");
                assert_eq!(location, " at lib.forge: line 7, column 14", "{location}");
            }
            other => panic!("expected call depth error, got: {other:?}"),
        }
    }

    // ── #880 restart backoff ────────────────────────────────────────────────

    fn crash_signal(agent: &str) -> FailureSignal {
        FailureSignal {
            agent_name: agent.to_string(),
            failure_type: FailureType::Crash,
            detail: "crash".to_string(),
        }
    }

    fn pending_handle() -> JoinHandle<Result<(), RuntimeError>> {
        tokio::spawn(async { std::future::pending::<Result<(), RuntimeError>>().await })
    }

    /// Paused time does not move on its own, so poll a bounded number of
    /// times instead of waiting on a wall-clock deadline.
    async fn yield_until_paused(mut condition: impl FnMut() -> bool, message: &str) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{message}");
    }

    const BACKOFF_SOURCE: &str = r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
  on crash: restart, self
"#;

    fn backoff_runtime() -> (WardedRuntime, Tracer) {
        let program = test_program(BACKOFF_SOURCE);
        let tracer = Tracer::with_capture();
        let runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        (runtime, tracer)
    }

    #[test]
    fn backoff_for_doubles_from_100ms_to_a_10s_cap() {
        assert_eq!(backoff_for(1), Duration::ZERO);
        assert_eq!(backoff_for(2), Duration::from_millis(100));
        assert_eq!(backoff_for(3), Duration::from_millis(200));
        assert_eq!(backoff_for(4), Duration::from_millis(400));
        assert_eq!(backoff_for(8), Duration::from_millis(6400));
        assert_eq!(backoff_for(9), Duration::from_secs(10));
        assert_eq!(backoff_for(50), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn second_consecutive_failure_defers_restart_until_due() {
        let (mut runtime, tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());

        // First failure: immediate restart.
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "worker") == 1,
            "first restart did not run",
        )
        .await;
        assert!(runtime.agents.contains_key("worker"));
        assert!(runtime.pending_restarts.is_empty());

        // Second consecutive failure: stopped at once, respawn deferred 100 ms.
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert!(!runtime.agents.contains_key("worker"));
        assert_eq!(runtime.pending_restarts.len(), 1);
        assert_eq!(
            runtime.pending_restarts["worker"].due - tokio::time::Instant::now(),
            Duration::from_millis(100)
        );

        let supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(50)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            said_count(&tracer, "worker"),
            1,
            "restart ran before its pause expired"
        );

        tokio::time::advance(Duration::from_millis(60)).await;
        yield_until_paused(
            || said_count(&tracer, "worker") == 2,
            "deferred restart did not run",
        )
        .await;
        yield_until_paused(
            || supervisor.is_finished(),
            "run did not end after the restart",
        )
        .await;
        assert!(supervisor.await.expect("supervisor join").is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn restart_after_ten_seconds_running_resets_the_streak() {
        let (mut runtime, tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "worker") == 1,
            "first restart did not run",
        )
        .await;

        tokio::time::advance(Duration::from_secs(10)).await;

        // The instance ran for 10 s, so this failure is a first failure again.
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert!(runtime.agents.contains_key("worker"));
        assert!(runtime.pending_restarts.is_empty());
        yield_until_paused(
            || said_count(&tracer, "worker") == 2,
            "reset restart did not run",
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_the_pause_ends_the_run_at_once() {
        let (mut runtime, tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "worker") == 1,
            "first restart did not run",
        )
        .await;
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 1);

        let signal_tx = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });
        signal_tx
            .send(AgentSignal::Shutdown)
            .await
            .expect("queue shutdown");
        yield_until_paused(|| supervisor.is_finished(), "shutdown waited for the pause").await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(said_count(&tracer, "worker"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn release_cancels_a_pending_restart() {
        let (mut runtime, tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "worker") == 1,
            "first restart did not run",
        )
        .await;
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 1);

        runtime.release("worker");
        assert!(runtime.pending_restarts.is_empty());

        let supervisor = tokio::spawn(async move { runtime.run().await });
        yield_until_paused(|| supervisor.is_finished(), "released run did not end").await;
        assert!(supervisor.await.expect("supervisor join").is_ok());
        assert_eq!(said_count(&tracer, "worker"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn after_n_counts_at_the_failure_not_at_the_delayed_restart() {
        let program = test_program(
            r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
  on crash: restart, self
    after 2: escalate
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "worker") == 1,
            "first restart did not run",
        )
        .await;
        // Second failure hits `after 2` at once, with no backoff pause.
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert!(runtime.degraded_agents.contains("worker"));
        assert!(runtime.pending_restarts.is_empty());
        assert!(runtime.agents.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn scope_siblings_restart_together_after_the_pauses() {
        let program = test_program(
            r#"event Hold
  n: Number

agent a
  on start
    say "a"
agent b
  subscribe Hold
  on start
    say "b"
  on Hold(n: Number)
    say "b"

warden boss
  manages [a, b]
  on crash: restart, all
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());

        runtime.handle_signal(crash_signal("a")).await.unwrap();
        yield_until_paused(
            || said_count(&tracer, "a") == 1 && said_count(&tracer, "b") == 1,
            "first scope restart did not run",
        )
        .await;

        // Second failure of `a`: `b` is not stopped until the pause ends.
        runtime.handle_signal(crash_signal("a")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 1);
        assert!(!runtime.agents.contains_key("a"));
        assert!(runtime.agents.contains_key("b"));

        let _supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(50)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(said_count(&tracer, "a"), 1);
        assert_eq!(said_count(&tracer, "b"), 1);

        tokio::time::advance(Duration::from_millis(60)).await;
        yield_until_paused(
            || said_count(&tracer, "a") == 2 && said_count(&tracer, "b") == 2,
            "scope restart did not run after the pause",
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn max_retries_counts_at_the_failure_not_at_the_delayed_restart() {
        let program = test_program(
            r#"agent worker
  on start
    say "worker"

warden boss
  manages [worker]
  on crash: restart, self
  max_retries 2 per 1h then escalate
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        let err = runtime
            .handle_signal(crash_signal("worker"))
            .await
            .expect_err("second failure trips max_retries at once");
        assert!(
            matches!(err, RuntimeError::RetryLimitExceeded { .. }),
            "{err:?}"
        );
        assert!(runtime.pending_restarts.is_empty());
    }

    const SCOPE_ALL_SOURCE: &str = r#"agent a
  on start
    say "a"

agent b
  on start
    say "b"

warden boss
  manages [a, b]
  on crash: restart, all
  on stuck: escalate, self
"#;

    fn captured_runtime(source: &str) -> (WardedRuntime, Tracer) {
        let program = test_program(source);
        let tracer = Tracer::with_capture();
        let runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        (runtime, tracer)
    }

    fn stuck_signal(agent: &str) -> FailureSignal {
        FailureSignal {
            agent_name: agent.to_string(),
            failure_type: FailureType::Stuck,
            detail: "stuck".to_string(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn escalated_sibling_stays_out_of_a_deferred_scope_restart() {
        let (mut runtime, tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.handle_signal(crash_signal("a")).await.unwrap();
        runtime.handle_signal(stuck_signal("b")).await.unwrap();
        assert!(runtime.degraded_agents.contains("b"));
        assert!(!runtime.agents.contains_key("b"));

        let supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(101)).await;
        yield_until_paused(|| supervisor.is_finished(), "run did not finish").await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(started_count(&tracer, "a"), 1);
        assert_eq!(
            started_count(&tracer, "b"),
            0,
            "the escalated sibling was restarted by the scope"
        );
    }

    /// A sibling that crashed but is not reaped yet keeps its handle, so the
    /// loop still sees the crash.
    #[tokio::test(start_paused = true)]
    async fn scope_restart_leaves_a_crashed_sibling_to_the_loop() {
        let (mut runtime, _tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(
            &mut runtime,
            "b",
            tokio::spawn(async { Err(RuntimeError::FlowError("crashed".to_string())) }),
        );
        let b = runtime.agents["b"].instance_id;
        yield_until_paused(|| runtime.agents["b"].handle.is_finished(), "b did not end").await;

        runtime.handle_signal(crash_signal("a")).await.unwrap();
        assert!(runtime.agents.contains_key("a"));
        assert_eq!(
            runtime.agents.get("b").map(|agent| agent.instance_id),
            Some(b),
            "the scope restart dropped the sibling's crash"
        );
    }

    #[tokio::test]
    async fn a_nudge_outdates_only_older_reports_about_turns() {
        let (mut runtime, _tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        let worker = runtime.agents.get_mut("worker").unwrap();
        worker.nudges = 1;
        let origin = worker.instance_id;
        let agent_name = || "worker".to_string();
        let accepted = |nudges, signal| {
            let signal = Box::new(signal);
            runtime
                .origin_checked(AgentSignal::From {
                    origin,
                    nudges,
                    signal,
                })
                .is_some()
        };
        let stuck = || AgentSignal::Stuck {
            agent_name: agent_name(),
        };
        assert!(!accepted(0, stuck()));
        assert!(accepted(1, stuck()));
        assert!(accepted(
            0,
            AgentSignal::Timeout {
                agent_name: agent_name(),
            }
        ));
    }

    /// `poll_agents` holds a clean end back while signals are queued. The
    /// sibling counts as ended although its new handle is not finished yet.
    #[tokio::test(start_paused = true)]
    async fn scope_restart_leaves_a_sibling_whose_clean_end_is_held_back() {
        let (mut runtime, _tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "b", tokio::spawn(async { Ok(()) }));
        let b = runtime.agents["b"].instance_id;
        yield_until_paused(|| runtime.agents["b"].handle.is_finished(), "b did not end").await;
        runtime
            .signal_sender()
            .try_send(AgentSignal::Stuck {
                agent_name: "a".to_string(),
            })
            .expect("queue signal");
        let (waker, _) = counting_waker();
        {
            let mut poll = std::pin::pin!(poll_agents(&mut runtime.agents, &runtime.signal_tx));
            assert!(poll_once(poll.as_mut(), &waker).is_pending());
        }
        assert!(!runtime.agents["b"].handle.is_finished());

        let mut restarts = Vec::new();
        runtime
            .apply_scope(vec![("b".to_string(), b)], &mut restarts)
            .await
            .unwrap();
        assert!(restarts.is_empty());
        assert_eq!(runtime.agents["b"].instance_id, b);
    }

    #[tokio::test(start_paused = true)]
    async fn sibling_released_in_the_pause_keeps_running() {
        let (mut runtime, _tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());
        let b = runtime.agents["b"].instance_id;
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.handle_signal(crash_signal("a")).await.unwrap();
        runtime.release("b");

        runtime.execute_due_restart("a").await.unwrap();
        assert!(runtime.agents.contains_key("a"));
        assert_eq!(runtime.agents["b"].instance_id, b);
        assert!(!runtime.agents["b"].handle.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn queued_signals_hold_a_due_restart_back_only_once() {
        let (mut runtime, _tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        let bus = runtime.event_bus().clone();
        let mut restarted_rx =
            bus.write()
                .await
                .subscribe("WardenRestarted", "signal-stream-test", None);
        let signal_tx = runtime.signal_sender();
        for _ in 0..2 {
            signal_tx
                .try_send(AgentSignal::Stuck {
                    agent_name: "ghost".to_string(),
                })
                .expect("queue signal");
        }
        signal_tx
            .try_send(AgentSignal::Shutdown)
            .expect("queue shutdown");
        tokio::time::advance(Duration::from_millis(101)).await;

        runtime.run().await.unwrap();
        assert!(
            restarted_rx.try_recv().is_ok(),
            "the signals held the due restart back"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn released_and_adopted_sibling_is_untouched_by_a_deferred_scope_restart() {
        let (mut runtime, tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        let blueprint = runtime.blueprints["b"].clone();
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.handle_signal(crash_signal("a")).await.unwrap();

        // Release and adopt again as a new instance while `a` waits.
        runtime.release("b");
        runtime.stop_agent("b").await;
        runtime.adopt("b", blueprint);
        runtime.spawn_one("b").await.unwrap();
        yield_until_paused(
            || started_count(&tracer, "b") == 1,
            "the adopted sibling did not start",
        )
        .await;

        let supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(101)).await;
        yield_until_paused(|| supervisor.is_finished(), "run did not finish").await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(started_count(&tracer, "a"), 1);
        assert_eq!(
            started_count(&tracer, "b"),
            1,
            "the deferred scope restarted the released and adopted sibling"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sibling_that_restarted_itself_is_not_restarted_again() {
        let (mut runtime, tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.handle_signal(crash_signal("a")).await.unwrap();

        // `b` fails on its own during the pause and restarts immediately.
        runtime.handle_signal(crash_signal("b")).await.unwrap();
        yield_until_paused(
            || started_count(&tracer, "b") == 1,
            "the sibling did not restart itself",
        )
        .await;

        let supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(101)).await;
        yield_until_paused(|| supervisor.is_finished(), "run did not finish").await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(started_count(&tracer, "a"), 1);
        assert_eq!(
            started_count(&tracer, "b"),
            1,
            "the sibling that restarted itself was restarted again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn two_scope_all_restarts_due_in_the_same_tick_give_one_new_instance_each() {
        let (mut runtime, tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        insert_custom_agent(&mut runtime, "b", pending_handle());
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.consecutive_failures.insert("b".to_string(), 1);

        // `b` fails first and captures `a`'s running instance; `a` fails next.
        runtime.handle_signal(crash_signal("b")).await.unwrap();
        runtime.handle_signal(crash_signal("a")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 2);
        let due: Vec<_> = runtime
            .pending_restarts
            .values()
            .map(|pending| pending.due)
            .collect();
        assert!(due[0] == due[1], "the two restarts are not due together");
        tokio::time::advance(Duration::from_millis(101)).await;

        // Same sorted order as the run loop.
        runtime.execute_due_restart("a").await.unwrap();
        yield_until_paused(
            || started_count(&tracer, "a") == 1,
            "a did not start at its due time",
        )
        .await;
        runtime.execute_due_restart("b").await.unwrap();
        yield_until_paused(
            || started_count(&tracer, "b") == 1,
            "b did not start at its due time",
        )
        .await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            started_count(&tracer, "a"),
            1,
            "the second due restart stopped the instance the first had just started"
        );
        assert_eq!(started_count(&tracer, "b"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sibling_that_ended_in_the_pause_is_not_started_again() {
        let (mut runtime, tracer) = captured_runtime(SCOPE_ALL_SOURCE);
        insert_custom_agent(&mut runtime, "a", pending_handle());
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        let ending_b = tokio::spawn(async move {
            let _ = end_rx.await;
            Ok::<(), RuntimeError>(())
        });
        insert_custom_agent(&mut runtime, "b", ending_b);
        runtime.consecutive_failures.insert("a".to_string(), 1);
        runtime.handle_signal(crash_signal("a")).await.unwrap();

        end_tx.send(()).unwrap();
        yield_until_paused(
            || {
                runtime
                    .agents
                    .get("b")
                    .is_some_and(|agent| agent.handle.is_finished())
            },
            "the sibling did not end during the pause",
        )
        .await;

        let supervisor = tokio::spawn(async move { runtime.run().await });
        tokio::time::advance(Duration::from_millis(101)).await;
        yield_until_paused(|| supervisor.is_finished(), "run did not finish").await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(started_count(&tracer, "a"), 1);
        assert_eq!(
            started_count(&tracer, "b"),
            0,
            "the sibling that ended during the pause was started again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_lists_an_agent_waiting_out_its_restart_pause() {
        let (mut runtime, _tracer) = backoff_runtime();
        let snapshots = Arc::new(RwLock::new(Vec::new()));
        runtime = runtime.with_shared_snapshots(snapshots.clone());
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 1);

        assert!(
            runtime
                .snapshot()
                .managed_agents
                .contains(&"worker".to_string()),
            "the snapshot dropped the agent waiting for its restart"
        );
        let shared = snapshots.read().await;
        assert!(
            shared
                .iter()
                .any(|snapshot| snapshot.managed_agents.contains(&"worker".to_string())),
            "the shared snapshot dropped the agent waiting for its restart: {shared:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn queued_shutdown_beats_a_due_restart() {
        let (mut runtime, _tracer) = backoff_runtime();
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert_eq!(runtime.pending_restarts.len(), 1);

        let bus = runtime.event_bus().clone();
        let mut restarted_rx =
            bus.write()
                .await
                .subscribe("WardenRestarted", "queued-shutdown-test", None);
        let signal_tx = runtime.signal_sender();
        signal_tx
            .send(AgentSignal::Shutdown)
            .await
            .expect("queue shutdown");
        tokio::time::advance(Duration::from_millis(101)).await;

        let supervisor = tokio::spawn(async move { runtime.run().await });
        yield_until_paused(
            || supervisor.is_finished(),
            "shutdown did not beat the due restart",
        )
        .await;
        let result = supervisor.await.expect("supervisor join");
        assert!(result.is_ok(), "{result:?}");
        assert!(
            restarted_rx.try_recv().is_err(),
            "the due restart ran before the queued shutdown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn warden_max_retries_covers_an_agent_override() {
        let program = test_program(
            r#"agent worker
  warden_override
    on crash: restart, self
  on start
    say "worker"

warden boss
  manages [worker]
  on crash: escalate, self
  max_retries 2 per 1h then escalate
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.handle_signal(crash_signal("worker")).await.unwrap();
        assert!(
            !runtime.degraded_agents.contains("worker"),
            "the override policy did not restart the agent"
        );
        let err = runtime
            .handle_signal(crash_signal("worker"))
            .await
            .expect_err("max_retries must cover the agent override too");
        assert!(
            matches!(err, RuntimeError::RetryLimitExceeded { .. }),
            "{err:?}"
        );
    }

    async fn ask_wake(
        wake_tx: &mpsc::Sender<WakeRequest>,
        agent: &str,
    ) -> Result<WakeReply, WakeError> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        wake_tx
            .send(WakeRequest {
                agent_name: agent.to_string(),
                reply,
            })
            .await
            .expect("send wake request");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("wake answer within the bound")
            .expect("wake reply channel")
    }

    #[tokio::test]
    async fn wake_refuses_an_escalated_agent() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_serve_lifetime(true);
        runtime.degraded_agents.insert("worker".to_string());
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        let answer = ask_wake(&wake_tx, "worker").await;
        assert!(matches!(answer, Err(WakeError::Escalated)), "{answer:?}");
        assert_eq!(started_count(&tracer, "worker"), 0);

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wake_refuses_an_agent_waiting_out_its_restart_pause() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_serve_lifetime(true);
        runtime.pending_restarts.insert(
            "worker".to_string(),
            PendingRestart {
                action: WardAction {
                    warden_name: "boss".to_string(),
                    agent_name: "worker".to_string(),
                    failure_type: FailureType::Crash,
                    response: WardResponse::Restart,
                    scope: WardScope::This,
                    retry_count: 2,
                },
                due: tokio::time::Instant::now() + Duration::from_secs(3600),
                scope_targets: Vec::new(),
            },
        );
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        let answer = ask_wake(&wake_tx, "worker").await;
        assert!(matches!(answer, Err(WakeError::Restarting)), "{answer:?}");
        assert_eq!(started_count(&tracer, "worker"), 0);

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wake_refuses_an_ended_instance_whose_end_was_not_handled_yet() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_serve_lifetime(true);
        insert_custom_agent(&mut runtime, "worker", pending_handle());
        runtime.agents.get_mut("worker").expect("agent").ended = true;
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        let answer = ask_wake(&wake_tx, "worker").await;
        assert!(matches!(answer, Err(WakeError::Restarting)), "{answer:?}");
        assert_eq!(started_count(&tracer, "worker"), 0);

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wake_refuses_at_max_agents() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_serve_lifetime(true);
        runtime.set_max_agents(Some(1));
        runtime
            .instance_registry
            .write()
            .await
            .register("other", None);
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        let answer = ask_wake(&wake_tx, "worker").await;
        assert!(matches!(answer, Err(WakeError::MaxAgents(1))), "{answer:?}");
        assert_eq!(started_count(&tracer, "worker"), 0);

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_refused_wake_keeps_the_failure_history() {
        let (mut runtime, _tracer) = backoff_runtime();
        runtime.set_max_agents(Some(1));
        runtime
            .instance_registry
            .write()
            .await
            .register("other", None);
        let now = runtime.timestamp_ms();
        runtime
            .warden
            .retry_tracker
            .record("worker", FailureType::Crash, now);
        runtime.consecutive_failures.insert("worker".to_string(), 1);
        runtime
            .lineage
            .insert("worker".to_string(), AgentIdentity::new("worker"));
        let (reply, answer) = tokio::sync::oneshot::channel();
        runtime
            .answer_wake_request(WakeRequest {
                agent_name: "worker".to_string(),
                reply,
            })
            .await;
        let answer = answer.await.expect("reply channel");
        assert!(matches!(answer, Err(WakeError::MaxAgents(1))), "{answer:?}");
        let crashes = runtime
            .warden
            .retry_tracker
            .count("worker", FailureType::Crash);
        assert_eq!(crashes, 1);
        assert!(runtime.consecutive_failures.contains_key("worker"));
        assert!(runtime.lineage.contains_key("worker"));
    }

    /// Two wardens wake an agent each while one slot is free. Both starts are
    /// held at the registry until both are on their way.
    #[tokio::test]
    async fn two_wardens_cannot_take_the_same_free_slot() {
        // The subscription keeps the started agent alive, and so in its slot.
        let program = test_program(
            r#"event Hold
  q: Text

agent worker
  subscribe Hold
  on Hold(q: Text)
    say q

warden boss
  manages [worker]
  on crash: restart, self
"#,
        );
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let wake = || {
            let decl = test_warden_decl(&program);
            let mut runtime = WardedRuntime::new(decl, &program, test_providers(), None);
            runtime.instance_registry = registry.clone();
            runtime.set_max_agents(Some(1));
            async move {
                let (reply, answer) = tokio::sync::oneshot::channel();
                let agent_name = "worker".to_string();
                runtime
                    .answer_wake_request(WakeRequest { agent_name, reply })
                    .await;
                let started = answer.await.expect("reply channel").is_ok();
                (runtime, started)
            }
        };
        let held = registry.read().await;
        let (a, b, ()) = tokio::join!(wake(), wake(), async {
            tokio::task::yield_now().await;
            drop(held);
        });
        assert_eq!([a.1, b.1].iter().filter(|started| **started).count(), 1);
        for mut runtime in [a.0, b.0] {
            let _ = runtime.stop_agents(&["worker".to_string()]).await;
        }
    }

    #[tokio::test]
    async fn a_restart_is_not_refused_at_max_agents() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_max_agents(Some(1));
        runtime
            .instance_registry
            .write()
            .await
            .register("other", None);
        runtime
            .restart_now(
                WardAction {
                    warden_name: "boss".to_string(),
                    agent_name: "worker".to_string(),
                    failure_type: FailureType::Crash,
                    response: WardResponse::Restart,
                    scope: WardScope::This,
                    retry_count: 1,
                },
                Vec::new(),
            )
            .await
            .expect("another agent at the limit must not end the warden");
        yield_until(
            || started_count(&tracer, "worker") == 1,
            "the restarted agent did not start",
        )
        .await;
    }

    #[tokio::test]
    async fn wake_refuses_when_the_run_owner_is_stopped() {
        let (mut runtime, _tracer) = backoff_runtime();
        let owner = RunOwner::new();
        owner.seal();
        runtime.set_run_owner(owner);
        let (reply, answer) = tokio::sync::oneshot::channel();
        runtime
            .answer_wake_request(WakeRequest {
                agent_name: "worker".to_string(),
                reply,
            })
            .await;
        let answer = answer.await.expect("reply channel");
        assert!(matches!(answer, Err(WakeError::Stopped)), "{answer:?}");
        assert!(runtime.agents.is_empty());
        assert!(runtime
            .instance_registry
            .read()
            .await
            .find_by_name("worker")
            .is_empty());
    }

    #[tokio::test]
    async fn dropped_wake_request_starts_nothing() {
        let program = test_program(
            r#"agent a
  on start
    say "a"

agent b
  on start
    say "b"

warden boss
  manages [a, b]
  on crash: restart, self
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        runtime.set_serve_lifetime(true);
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        let (reply, dropped) = tokio::sync::oneshot::channel();
        drop(dropped);
        wake_tx
            .send(WakeRequest {
                agent_name: "b".to_string(),
                reply,
            })
            .await
            .unwrap();
        // Requests are taken in order, so the answer for `a` means the dropped
        // request for `b` was taken up first and started nothing.
        assert!(ask_wake(&wake_tx, "a").await.is_ok());
        yield_until(
            || started_count(&tracer, "a") == 1,
            "the request behind the dropped one did not start its agent",
        )
        .await;
        assert_eq!(
            started_count(&tracer, "b"),
            0,
            "a request taken up after its asker gave up started an agent"
        );

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wake_starts_a_fresh_attempt_1_lineage() {
        let (mut runtime, tracer) = backoff_runtime();
        runtime.set_serve_lifetime(true);
        runtime
            .lineage
            .insert("worker".to_string(), AgentIdentity::new("worker"));
        let wake_tx = runtime.wake_sender();
        let signals = runtime.signal_sender();
        let supervisor = tokio::spawn(async move { runtime.run().await });

        assert!(ask_wake(&wake_tx, "worker").await.is_ok());
        yield_until(
            || started_count(&tracer, "worker") == 1,
            "the woken agent did not start",
        )
        .await;
        let started = tracer
            .captured_log()
            .into_iter()
            .find(|(name, value)| name == "AgentStarted" && value["agent"] == "worker")
            .expect("AgentStarted");
        assert_eq!(started.1["attempt"], 1);
        assert!(started.1.get("previous_instance_id").is_none());

        signals.send(AgentSignal::Shutdown).await.unwrap();
        assert!(supervisor.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wake_forgets_only_this_agents_failure_history() {
        let program = test_program(
            r#"agent worker
  on start
    retire

warden boss
  manages [worker]
  on crash: restart, self
  max_retries 5 per 1h then escalate
"#,
        );
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer),
        );
        let now = runtime.timestamp_ms();
        runtime
            .warden
            .retry_tracker
            .record("worker", FailureType::Crash, now);
        runtime
            .warden
            .retry_tracker
            .record("other", FailureType::Crash, now);
        runtime.consecutive_failures.insert("worker".to_string(), 1);

        let (reply, answer) = tokio::sync::oneshot::channel();
        runtime
            .answer_wake_request(WakeRequest {
                agent_name: "worker".to_string(),
                reply,
            })
            .await;
        let reply = answer.await.expect("reply channel").expect("wake started");
        assert!(matches!(reply, WakeReply::Started(..)));
        drop(reply);

        assert_eq!(
            runtime
                .warden
                .retry_tracker
                .count("worker", FailureType::Crash),
            0,
            "a wake start forgets this agent's retry count"
        );
        assert_eq!(
            runtime
                .warden
                .retry_tracker
                .count("other", FailureType::Crash),
            1
        );
        assert_eq!(
            runtime
                .warden
                .retry_tracker
                .group_count_in_window(now, 3_600_000),
            2,
            "the warden-wide max_retries window is kept"
        );
        assert!(
            !runtime.consecutive_failures.contains_key("worker"),
            "a wake start forgets this agent's backoff streak"
        );
        let _ = runtime.stop_agents(&["worker".to_string()]).await;
    }
}
