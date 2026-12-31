// FORGE warded runtime — issue #24
// Orchestrates agent lifecycle management: spawns agents as tokio tasks,
// monitors for crashes/stuck, and executes warden response decisions.

use std::collections::{HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::ast::*;
use crate::llm::registry::ProviderRegistry;
use uuid::Uuid;

use serde::Serialize;
use tokio::sync::RwLock;

use crate::runtime::agent::{
    declaration_has_shared_state, AgentProcess, AgentSignal, LiveStateClaim,
};
use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use crate::runtime::executor::{is_fatal_state_error, RunRecord, RuntimeError};
use crate::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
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
    handle: ManagedHandle,
    pub instance_id: Uuid,
}

/// A managed agent either still owns its join handle or has already reported
/// its result. A finished handle's output is read once; it is never polled or
/// awaited again.
enum ManagedHandle {
    Running(JoinHandle<Result<(), RuntimeError>>),
    Finished {
        result: Result<Result<(), RuntimeError>, tokio::task::JoinError>,
        scan: u64,
    },
}

impl ManagedHandle {
    fn abort(&self) {
        if let ManagedHandle::Running(handle) = self {
            handle.abort();
        }
    }
}

impl ManagedAgent {
    fn new(
        blueprint: AgentBlueprint,
        handle: JoinHandle<Result<(), RuntimeError>>,
        instance_id: Uuid,
    ) -> Self {
        Self {
            blueprint,
            handle: ManagedHandle::Running(handle),
            instance_id,
        }
    }
}

/// One admitted replacement to announce once the action's spawns are done (#703).
struct RestartRecord {
    agent_name: String,
    identity: AgentIdentity,
    cause: &'static str,
    retry_count: u64,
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

        Self {
            warden: Warden::new(warden_decl, tracer),
            agents: HashMap::new(),
            lineage: HashMap::new(),
            blueprints,
            event_bus,
            instance_registry,
            signal_tx,
            signal_rx,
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
        WardenSnapshot {
            name: self.warden.decl.name.node.clone(),
            managed_agents: self
                .agents
                .keys()
                .filter(|name| self.blueprints.contains_key(*name))
                .cloned()
                .collect(),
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
                    let err = self.stop_agents(&started).await.unwrap_or(err);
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
    /// (#680) — a Restart/Replace/Nudge/Downgrade subject and each scope
    /// sibling advance their own lineage independently of `RetryTracker`,
    /// which counts failures per type.
    async fn spawn_one(&mut self, name: &str) -> Result<AgentIdentity, RuntimeError> {
        let blueprint = self.blueprints.get(name).ok_or_else(|| {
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

        let context_ref = process.context().clone();
        if let Some(owner) = self.run_owner.clone() {
            // Admission under the system's run owner (#640 decisions 5 and 6):
            // identity before subscription, registry write guard then bus write
            // guard, and no suspension point after the guards are taken.
            let instance_id = process.identity().instance_id;
            let process_state = process.process_state();
            process = process.with_identity_token().with_run_owner(owner.clone());
            let mut registry = self.instance_registry.write().await;
            if owner.is_stopped() {
                return Err(spawn_refused());
            }
            let mut bus_guard = self.event_bus.write().await;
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
                    owner.forget_instance(&instance_id);
                    registry.unregister(&instance_id);
                    bus_guard.unsubscribe_instance(&instance_id);
                    return Err(spawn_refused());
                }
            };
            drop(bus_guard);
            drop(registry);
            self.lineage.insert(name.to_string(), identity.clone());
            self.agents.insert(
                name.to_string(),
                ManagedAgent::new(blueprint.clone(), handle, instance_id),
            );
            return Ok(identity);
        }

        // Lock order: instance registry, then event bus (no path takes them in
        // reverse). Keep the registry write guard until the subscriptions exist
        // so no observer sees a live instance before it is on the bus (#575).
        let instance_id = process.identity().instance_id;
        let process_state = process.process_state();
        let mut registry = self.instance_registry.write().await;
        registry.register_with_id_with_context_and_state(
            instance_id,
            name,
            None,
            context_ref,
            process_state,
        );
        process = process
            .with_identity_token()
            .with_event_bus(self.event_bus.clone())
            .await;
        drop(registry);

        let handle = tokio::spawn(async move { process.run().await });

        self.lineage.insert(name.to_string(), identity.clone());
        self.agents.insert(
            name.to_string(),
            ManagedAgent::new(blueprint.clone(), handle, instance_id),
        );

        Ok(identity)
    }

    /// Stop one agent: forget its registry entry and bus subscriptions before
    /// aborting it and waiting under the shared `STOP_JOIN_LIMIT` (#576).
    /// Returns the fatal state error of the joined task, if it ended with one.
    async fn stop_agent(&mut self, name: &str) -> Option<RuntimeError> {
        self.stop_agents(&[name.to_string()]).await
    }

    /// Stop a group of agents: unregister and unsubscribe every one of them
    /// before aborting, then wait for the whole group under one shared
    /// `STOP_JOIN_LIMIT` (#576). `abort()` only lands at the task's next
    /// `.await`, and a task inside a synchronous call must not stall the
    /// supervision loop — nor multiply the bound by the group size.
    async fn stop_agents(&mut self, names: &[String]) -> Option<RuntimeError> {
        let stopped = self.remove_agents(names).await;
        if stopped.is_empty() {
            return None;
        }
        let names: Vec<String> = stopped.iter().map(|(name, _)| name.clone()).collect();
        let deadline = tokio::time::Instant::now() + STOP_JOIN_LIMIT;
        let mut fatal = None;
        let mut all_stopped = true;
        for (_, handle) in stopped {
            match handle {
                ManagedHandle::Running(handle) => {
                    match tokio::time::timeout_at(deadline, handle).await {
                        Ok(Ok(Err(err))) => {
                            if is_fatal_state_error(&err) && fatal.is_none() {
                                fatal = Some(err);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {
                            all_stopped = false;
                        }
                    }
                }
                ManagedHandle::Finished { result, .. } => {
                    if let Ok(Err(err)) = result {
                        if is_fatal_state_error(&err) && fatal.is_none() {
                            fatal = Some(err);
                        }
                    }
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
        fatal
    }

    /// Remove agents from supervision, unregister, unsubscribe and forget them
    /// from the owner, and abort their tasks. Without a system owner every
    /// task is aborted before the cleanup locks are taken (#692). Returns the
    /// aborted handles so the caller chooses whether to wait for them.
    async fn remove_agents(&mut self, names: &[String]) -> Vec<(String, ManagedHandle)> {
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
    /// `STOP_JOIN_LIMIT` wait.
    async fn stop_agents_terminal(&mut self, names: &[String], label: &str) {
        if let Some(owner) = self.run_owner.clone() {
            // `seal` aborts every task the owner tracks. `WardedRuntime` is
            // public and `spawn_all` may run before `set_run_owner`, so an
            // agent that is not an owner task is aborted per handle (#655).
            owner.seal();
            for name in names {
                if let Some(agent) = self.agents.remove(name) {
                    agent.handle.abort();
                }
            }
        } else if tokio::time::timeout(STOP_JOIN_LIMIT, self.stop_agents(names))
            .await
            .is_err()
        {
            eprintln!(
                "[warden] {}: stop did not finish within {:?}; continuing to return the {} error",
                self.warden.decl.name.node, STOP_JOIN_LIMIT, label,
            );
        }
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
        self.stop_agents_terminal(&names, "inbox-overflow").await;
        self.update_shared_snapshot().await;
        Err(error)
    }

    /// Terminal path for a fatal state error (#615): stop every agent in the
    /// group, keep the snapshot current, and return the error.
    async fn terminal_storage_error(&mut self, error: RuntimeError) -> Result<(), RuntimeError> {
        let names: Vec<String> = self.agents.keys().cloned().collect();
        self.stop_agents_terminal(&names, "storage").await;
        self.update_shared_snapshot().await;
        Err(error)
    }

    /// The main monitoring loop.
    /// Watches for agent crashes (JoinHandle completion) and stuck signals.
    /// Returns when all agents have exited normally or escalation is triggered.
    pub async fn run(&mut self) -> Result<(), RuntimeError> {
        let mut overflow_rx = match self.overflow_rx.clone() {
            Some(rx) => rx,
            None => self.event_bus.read().await.overflow_watch(),
        };
        let mut scan = 0u64;
        loop {
            let overflow = overflow_rx.borrow().clone();
            if let Some(err) = overflow {
                return self.stop_for_overflow(err).await;
            }
            // If no agents left, we're done
            if self.agents.is_empty() {
                break;
            }

            tokio::select! {
                biased;
                // An overflow wakes a warden even when every agent is idle.
                _ = overflow_rx.changed() => {
                    let overflow = overflow_rx.borrow().clone();
                    if let Some(err) = overflow {
                        return self.stop_for_overflow(err).await;
                    }
                }
                // Poll agent completions and queued signals in one wake. An
                // error end is reported before queued signals; a clean end
                // waits until the signal channel is empty.
                outcome = poll_agents(&mut self.agents, &mut self.signal_rx, &mut scan) => {
                    match outcome {
                        PollOutcome::Agent(name, instance_id, result) => {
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
                                        self.stop_agents_terminal(&names, "inbox-overflow").await;
                                        self.update_shared_snapshot().await;
                                        return Err(runtime_err);
                                    }
                                    // An exit stops the group and ends supervision
                                    // without a warden signal, restart or escalation
                                    // (#747).
                                    if matches!(&runtime_err, RuntimeError::Exit(_)) {
                                        let names: Vec<String> = self.agents.keys().cloned().collect();
                                        self.stop_agents_terminal(&names, "exit").await;
                                        self.update_shared_snapshot().await;
                                        return Err(runtime_err);
                                    }
                                    if Self::is_stop_refusal(&runtime_err) {
                                        return Ok(());
                                    }
                                    if is_fatal_state_error(&runtime_err) {
                                        return self.terminal_storage_error(runtime_err).await;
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
                                        let _ = self.handle_signal(fs).await;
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
                                        return Ok(());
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
                                    // A cancelled join while the owner is stopped is the
                                    // stop, not a crash: no failure signal, no
                                    // `ward_action` trace and no restart, and supervision
                                    // ends here (#640 decision 16, #655).
                                    if join_err.is_cancelled()
                                        && self
                                            .run_owner
                                            .as_ref()
                                            .is_some_and(|owner| owner.is_stopped())
                                    {
                                        return Ok(());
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
                        PollOutcome::Signal(signal) => {
                            // A stop sealed elsewhere is not a supervision failure, and
                            // a signal that was queued before it is stale: stop acting
                            // and return cleanly without handling it (#655).
                            if self
                                .run_owner
                                .as_ref()
                                .is_some_and(|owner| owner.is_stopped())
                            {
                                return Ok(());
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
                                    let names: Vec<String> = self.agents.keys().cloned().collect();
                                    if let Some(err) = self.stop_agents(&names).await {
                                        return self.terminal_storage_error(err).await;
                                    }
                                    self.update_shared_snapshot().await;
                                    break;
                                }
                                // Nested wrappers never unwrap again (#679).
                                AgentSignal::From { .. } => {}
                            }
                        }
                    }
                }
            }

            // A stop sealed by another warden (or the system) is not a
            // supervision failure: stop acting and return cleanly.
            if self
                .run_owner
                .as_ref()
                .is_some_and(|owner| owner.is_stopped())
            {
                return Ok(());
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
        let AgentSignal::From { origin, signal } = signal else {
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
        if current.is_some_and(|instance| instance.instance_id == origin) {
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
        self.stop_agents_terminal(&names, "budget").await;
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
            return Err(RuntimeError::BudgetExceeded {
                spent: 0.0,
                budget: 0.0,
            });
        };
        match tracker.check_exhausted() {
            Err(crate::llm::cost_tracker::BudgetError::Exceeded { spent, budget }) => {
                Err(RuntimeError::BudgetExceeded { spent, budget })
            }
            Ok(()) => Err(RuntimeError::BudgetExceeded {
                spent: tracker.summary().total_cost_usd,
                budget: tracker.summary().budget_usd.unwrap_or(0.0),
            }),
        }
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
        self.stop_agents_terminal(&names, "retry-limit").await;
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
        Err(RuntimeError::RetryLimitExceeded {
            warden: self.warden.decl.name.node.clone(),
            agent: agent_name,
            retries,
            window,
        })
    }

    /// Execute a WardAction: nudge/restart/replace/escalate + scope.
    async fn execute_action(&mut self, action: WardAction) -> Result<(), RuntimeError> {
        let agent_name = action.agent_name.clone();

        match action.response {
            WardResponse::Nudge
            | WardResponse::Downgrade
            | WardResponse::Restart
            | WardResponse::Replace => {
                // v1: all four are restart (nudge with memory hint, downgrade model tier, and replace with config deferred)
                let mut restarts = Vec::new();
                if let Some(err) = self.stop_agent(&agent_name).await {
                    return self.terminal_storage_error(err).await;
                }
                if self.blueprints.contains_key(&agent_name) {
                    match self.spawn_one(&agent_name).await {
                        Ok(identity) => restarts.push(RestartRecord {
                            agent_name: agent_name.clone(),
                            identity,
                            cause: action.failure_type.as_str(),
                            retry_count: action.retry_count,
                        }),
                        Err(err) if Self::is_stop_refusal(&err) => return Ok(()),
                        Err(err) if is_fatal_state_error(&err) => {
                            return self.terminal_storage_error(err).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if let Err(err) = self
                    .apply_scope(action.scope, &agent_name, &mut restarts)
                    .await
                {
                    if !is_fatal_state_error(&err) {
                        self.publish_restarts(&restarts).await;
                    }
                    return Err(err);
                }
                self.publish_restarts(&restarts).await;
            }
            WardResponse::Escalate => {
                // Graceful degradation: stop the agent but continue running.
                // The wiki serves deterministic endpoints while the agent is degraded.
                let identity = self.lineage.get(&agent_name).cloned();
                if let Some(err) = self.stop_agent(&agent_name).await {
                    return self.terminal_storage_error(err).await;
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
                return Ok(()); // Continue running — do not crash the runtime
            }
        }

        Ok(())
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
    }

    /// Apply scope: restart affected agents beyond the failing one.
    async fn apply_scope(
        &mut self,
        scope: WardScope,
        failing_agent: &str,
        restarts: &mut Vec<RestartRecord>,
    ) -> Result<(), RuntimeError> {
        match scope {
            WardScope::This => { /* already handled the failing agent */ }
            WardScope::Downstream | WardScope::All => {
                // v1: downstream treated as all
                let mut other_names: Vec<String> = self
                    .agents
                    .keys()
                    .filter(|n| n.as_str() != failing_agent && self.blueprints.contains_key(*n))
                    .cloned()
                    .collect();
                other_names.sort();
                if let Some(err) = self.stop_agents(&other_names).await {
                    return self.terminal_storage_error(err).await;
                }
                for name in other_names {
                    match self.spawn_one(&name).await {
                        Ok(identity) => restarts.push(RestartRecord {
                            agent_name: name,
                            identity,
                            cause: "scope",
                            retry_count: 0,
                        }),
                        Err(err) if Self::is_stop_refusal(&err) => return Ok(()),
                        Err(err) if is_fatal_state_error(&err) => {
                            return self.terminal_storage_error(err).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        Ok(())
    }
}

/// One thing the supervision loop can act on: a finished agent or a queued
/// signal.
#[derive(Debug)]
enum PollOutcome {
    Agent(
        String,
        Uuid,
        Result<Result<(), RuntimeError>, tokio::task::JoinError>,
    ),
    Signal(Option<AgentSignal>),
}

/// Poll every managed handle once per wake and the signal receiver once. A
/// wake that completes nothing returns `Pending` with every handle's waker
/// registered, so an idle warden sleeps instead of spinning.
///
/// Priority is: an error end, then a queued signal, then a clean end. A clean
/// end waits while the signal channel holds messages, so a successful
/// recovery's `Stuck` is still handled; an error end is reported at once,
/// before queued signals, which then become stale. Among ready completions the
/// one observed first wins, with an error winning a tie from the same scan, so
/// a restart loop cannot hide another agent's result. A completed handle's
/// result is stored and the handle is never polled or awaited again; the
/// waiting clean entry stays in the map so `origin_checked` still sees the
/// instance.
async fn poll_agents(
    agents: &mut HashMap<String, ManagedAgent>,
    signal_rx: &mut mpsc::Receiver<AgentSignal>,
    scan: &mut u64,
) -> PollOutcome {
    poll_fn(|cx| {
        // An empty map never returns and never wakes: nothing to supervise.
        if agents.is_empty() {
            return Poll::Pending;
        }
        *scan = scan.wrapping_add(1);
        let current = *scan;
        for agent in agents.values_mut() {
            let ManagedHandle::Running(handle) = &mut agent.handle else {
                continue;
            };
            if let Poll::Ready(result) = Pin::new(handle).poll(cx) {
                agent.handle = ManagedHandle::Finished {
                    result,
                    scan: current,
                };
            }
        }
        let mut best_error: Option<(String, u64)> = None;
        let mut best_clean: Option<(String, u64)> = None;
        for (name, agent) in agents.iter() {
            let ManagedHandle::Finished { result, scan } = &agent.handle else {
                continue;
            };
            let slot = if matches!(result, Ok(Ok(()))) {
                &mut best_clean
            } else {
                &mut best_error
            };
            if slot.as_ref().is_none_or(|(_, prior)| *scan < *prior) {
                *slot = Some((name.clone(), *scan));
            }
        }
        let channel_empty = signal_rx.is_empty();
        let chosen_clean = if channel_empty {
            match (&best_error, &best_clean) {
                (Some((_, error_scan)), Some((_, clean_scan))) if clean_scan < error_scan => {
                    best_clean.clone()
                }
                (Some(_), _) => None,
                (None, clean) => clean.clone(),
            }
        } else {
            None
        };
        if let Some((name, _)) = chosen_clean {
            let agent = agents.remove(&name).expect("chosen clean agent");
            let ManagedHandle::Finished { result, .. } = agent.handle else {
                unreachable!("a chosen clean agent is finished");
            };
            return Poll::Ready(PollOutcome::Agent(name, agent.instance_id, result));
        }
        if let Some((name, _)) = best_error {
            let agent = agents.remove(&name).expect("chosen error agent");
            let ManagedHandle::Finished { result, .. } = agent.handle else {
                unreachable!("a chosen error agent is finished");
            };
            return Poll::Ready(PollOutcome::Agent(name, agent.instance_id, result));
        }
        match signal_rx.poll_recv(cx) {
            Poll::Ready(signal) => Poll::Ready(PollOutcome::Signal(signal)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// How long `stop_agent` waits for an aborted run loop to end. `abort()` only
/// takes effect at the task's next `.await`: a handler inside a synchronous
/// call (`file.read` on stalled storage) cannot be cancelled, and the warden
/// must not stop supervising every other agent for it.
const STOP_JOIN_LIMIT: Duration = Duration::from_secs(2);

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
        let mut cx = Context::from_waker(waker);
        future.poll(&mut cx)
    }

    async fn finished<T: Send + 'static>(value: T) -> JoinHandle<T> {
        let handle = tokio::spawn(async move { value });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        handle
    }

    /// #841: an idle supervised system must not be always runnable. The old
    /// yield loop woke itself on the first poll; a sleeping warden registers
    /// its wakers and does not.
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
        let (waker, counter) = counting_waker();
        let polled = {
            let mut run = Box::pin(runtime.run());
            poll_once(run.as_mut(), &waker)
        };
        assert!(polled.is_pending(), "idle warden returned");
        assert_eq!(
            counter.0.load(Ordering::SeqCst),
            0,
            "idle warden woke itself instead of sleeping"
        );
    }

    /// #841 point 1: a clean end waits while the signal channel holds
    /// messages, is woken for each queued signal, and returns clean once the
    /// channel is empty.
    #[tokio::test]
    async fn clean_end_waits_for_queued_signals() {
        let program = test_program(ONE_MANAGED_AGENT);
        let tracer = Tracer::with_capture();
        let mut runtime = WardedRuntime::new(
            test_warden_decl(&program),
            &program,
            test_providers(),
            Some(tracer.clone()),
        );
        insert_custom_agent(&mut runtime, "worker", finished(Ok(())).await);
        let stale_origin = Uuid::new_v4();
        let signals = runtime.signal_sender();
        for signal in [
            AgentSignal::Stuck {
                agent_name: "worker".to_string(),
            },
            AgentSignal::Crash {
                agent_name: "worker".to_string(),
            },
        ] {
            signals
                .send(AgentSignal::From {
                    origin: stale_origin,
                    signal: Box::new(signal),
                })
                .await
                .unwrap();
        }

        let result = tokio::time::timeout(Duration::from_secs(5), runtime.run())
            .await
            .expect("warden did not return after draining signals");
        assert!(result.is_ok(), "warden returned error: {result:?}");
        assert_eq!(
            tracer
                .captured_log()
                .iter()
                .filter(|(name, v)| name == "stale_signal_dropped" && v["agent"] == "worker")
                .count(),
            2,
            "the clean end did not wait for both queued signals"
        );
        assert!(runtime.agents.is_empty(), "the clean agent was not removed");
    }

    /// #841 point 1: a sender that reserves a slot and drops it without
    /// sending must not stall a clean end. The wait checks whether the
    /// receiver is empty, not channel capacity.
    #[tokio::test]
    async fn clean_end_ignores_a_reserved_signal_slot() {
        let program = test_program(ONE_MANAGED_AGENT);
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        insert_custom_agent(&mut runtime, "worker", finished(Ok(())).await);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let permit = tx.reserve().await.expect("reserve a signal slot");
        let (waker, counter) = counting_waker();
        let mut scan = 0;
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut runtime.agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        match polled {
            std::task::Poll::Ready(PollOutcome::Agent(name, _, result)) => {
                assert_eq!(name, "worker");
                assert!(matches!(result, Ok(Ok(()))), "result was {result:?}");
            }
            other => panic!("clean end was blocked by the reserved slot: {other:?}"),
        }
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        drop(permit);
    }

    /// #841 point 2: an empty map never returns and never wakes, even with a
    /// queued signal.
    #[tokio::test]
    async fn empty_map_never_returns_or_wakes() {
        let mut agents: HashMap<String, ManagedAgent> = HashMap::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.send(AgentSignal::Shutdown).await.unwrap();
        let (waker, counter) = counting_waker();
        let mut scan = 0;
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        assert!(polled.is_pending(), "empty map must never return");
        assert_eq!(counter.0.load(Ordering::SeqCst), 0, "empty map woke itself");
        assert_eq!(rx.len(), 1, "empty map consumed a queued signal");
    }

    /// #841 point 2: agents added, replaced or removed between calls are seen
    /// by the next scan.
    #[tokio::test]
    async fn poll_agents_sees_map_changes_between_calls() {
        let program = test_program(ONE_MANAGED_AGENT);
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (waker, counter) = counting_waker();
        let mut scan = 0;

        let pending = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        let pending_abort = pending.abort_handle();
        insert_custom_agent(&mut runtime, "worker", pending);
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut runtime.agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        assert!(polled.is_pending(), "a pending agent completed");
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);

        runtime.agents.clear();
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut runtime.agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        assert!(polled.is_pending(), "empty map returned after removal");

        insert_custom_agent(&mut runtime, "worker", finished(Ok(())).await);
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut runtime.agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        assert!(
            matches!(
                &polled,
                std::task::Poll::Ready(PollOutcome::Agent(_, _, Ok(Ok(()))))
            ),
            "an added clean agent was not reported: {polled:?}"
        );

        insert_custom_agent(
            &mut runtime,
            "worker",
            tokio::spawn(std::future::pending::<Result<(), RuntimeError>>()),
        );
        let replacement = finished(Ok(())).await;
        runtime.agents.get_mut("worker").unwrap().handle = ManagedHandle::Running(replacement);
        let polled = {
            let mut fut = Box::pin(poll_agents(&mut runtime.agents, &mut rx, &mut scan));
            poll_once(fut.as_mut(), &waker)
        };
        assert!(
            matches!(
                &polled,
                std::task::Poll::Ready(PollOutcome::Agent(_, _, Ok(Ok(()))))
            ),
            "a replaced handle was not observed: {polled:?}"
        );
        pending_abort.abort();
        drop(tx);
    }

    /// #841 point 3: an error end wins over a clean end from the same scan and
    /// over queued signals; a clean end waits for a queued signal and returns
    /// once the queue is empty.
    #[tokio::test]
    async fn error_end_beats_clean_and_clean_waits_for_signal() {
        let program = test_program(
            r#"agent clean
  on start
    say "clean"

agent failed
  on start
    say "failed"

warden boss
  manages [clean, failed]
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut scan = 0;

        insert_custom_agent(&mut runtime, "clean", finished(Ok(())).await);
        insert_custom_agent(
            &mut runtime,
            "failed",
            finished(Err(RuntimeError::LLMError("boom".to_string()))).await,
        );
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        match outcome {
            PollOutcome::Agent(name, _, Ok(Err(RuntimeError::LLMError(_)))) => {
                assert_eq!(name, "failed");
            }
            other => panic!("error end did not win over clean end: {other:?}"),
        }
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Ok(()))) if name.as_str() == "clean"
            ),
            "the clean end was not returned after the error"
        );

        insert_custom_agent(&mut runtime, "clean", finished(Ok(())).await);
        tx.send(AgentSignal::Shutdown).await.unwrap();
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(&outcome, PollOutcome::Signal(Some(AgentSignal::Shutdown))),
            "a clean end beat a queued signal"
        );
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Ok(()))) if name.as_str() == "clean"
            ),
            "the clean end did not return once the queue drained"
        );

        insert_custom_agent(
            &mut runtime,
            "failed",
            finished(Err(RuntimeError::LLMError("boom".to_string()))).await,
        );
        tx.send(AgentSignal::Shutdown).await.unwrap();
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Err(_))) if name.as_str() == "failed"
            ),
            "a queued signal beat an error end"
        );
        assert_eq!(rx.len(), 1, "the error end consumed the queued signal");
    }

    /// #841 point 4: an agent that ends again and again in a restart loop must
    /// not hide another agent's completion.
    #[tokio::test]
    async fn restart_loop_does_not_hide_another_agent() {
        let program = test_program(
            r#"agent noisy
  on start
    say "noisy"

agent quiet
  on start
    say "quiet"

warden boss
  manages [noisy, quiet]
"#,
        );
        let mut runtime =
            WardedRuntime::new(test_warden_decl(&program), &program, test_providers(), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut scan = 0;
        insert_custom_agent(
            &mut runtime,
            "noisy",
            finished(Err(RuntimeError::LLMError("boom".to_string()))).await,
        );
        insert_custom_agent(&mut runtime, "quiet", finished(Ok(())).await);

        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Err(_))) if name.as_str() == "noisy"
            ),
            "the same-scan error did not win: {outcome:?}"
        );

        insert_custom_agent(
            &mut runtime,
            "noisy",
            finished(Err(RuntimeError::LLMError("again".to_string()))).await,
        );
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Ok(()))) if name.as_str() == "quiet"
            ),
            "the restart loop hid the other agent: {outcome:?}"
        );
        let outcome = poll_agents(&mut runtime.agents, &mut rx, &mut scan).await;
        assert!(
            matches!(
                &outcome,
                PollOutcome::Agent(name, _, Ok(Err(_))) if name.as_str() == "noisy"
            ),
            "the deferred error was lost: {outcome:?}"
        );
        drop(tx);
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
            join_stopped(handle, Duration::from_millis(200)).await,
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
        managed.handle = ManagedHandle::Running(tokio::spawn(async move {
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
        }));
        runtime.agents.insert("worker".to_string(), managed);
        runtime.set_run_owner(RunOwner::new());
        // Aborting a task that has not been polled cancels it before the guard
        // exists, which would make this look like a stop that never aborted.
        polled_rx.await.expect("the agent task must be polled");

        runtime
            .stop_agents_terminal(&["worker".to_string()], "test")
            .await;

        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("the stop must abort the agent it dropped")
            .expect("the aborted task reports its drop");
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
            ManagedAgent::new(blueprint, handle, Uuid::new_v4()),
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
        let ManagedHandle::Running(handle) = &mut managed.handle else {
            panic!("agent handle must still be running");
        };
        let err = tokio::time::timeout(Duration::from_secs(10), handle)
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
}
