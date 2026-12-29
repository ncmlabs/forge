// FORGE warded runtime — issue #24
// Orchestrates agent lifecycle management: spawns agents as tokio tasks,
// monitors for crashes/stuck, and executes warden response decisions.

use std::collections::{HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::ast::*;
use crate::llm::registry::ProviderRegistry;
use uuid::Uuid;

use serde::Serialize;
use tokio::sync::RwLock;

use crate::runtime::agent::{AgentProcess, AgentSignal};
use crate::runtime::confidence::{ConfidentValue, Value};
use crate::runtime::event_bus::{EventBus, EventPayload, SharedEventBus};
use crate::runtime::executor::{RunRecord, RuntimeError};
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
}

// ── ManagedAgent ────────────────────────────────────────────────────────────

/// A running agent managed by a warden.
pub struct ManagedAgent {
    pub blueprint: AgentBlueprint,
    pub handle: JoinHandle<Result<(), RuntimeError>>,
    pub instance_id: Uuid,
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
        for name in names {
            if self.agents.contains_key(&name) {
                continue;
            }
            self.spawn_one(&name).await?;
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
            let stopping_flag = process.stopping_flag();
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
            registry.register_with_id_with_context_and_stopping(
                instance_id,
                name,
                None,
                context_ref,
                stopping_flag,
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
                ManagedAgent {
                    blueprint: blueprint.clone(),
                    handle,
                    instance_id,
                },
            );
            return Ok(identity);
        }

        // Lock order: instance registry, then event bus (no path takes them in
        // reverse). Keep the registry write guard until the subscriptions exist
        // so no observer sees a live instance before it is on the bus (#575).
        let instance_id = process.identity().instance_id;
        let stopping_flag = process.stopping_flag();
        let mut registry = self.instance_registry.write().await;
        registry.register_with_id_with_context_and_stopping(
            instance_id,
            name,
            None,
            context_ref,
            stopping_flag,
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
            ManagedAgent {
                blueprint: blueprint.clone(),
                handle,
                instance_id,
            },
        );

        Ok(identity)
    }

    /// Stop one agent: forget its registry entry and bus subscriptions before
    /// aborting it and waiting under the shared `STOP_JOIN_LIMIT` (#576).
    async fn stop_agent(&mut self, name: &str) {
        self.stop_agents(&[name.to_string()]).await;
    }

    /// Stop a group of agents: unregister and unsubscribe every one of them
    /// before aborting, then wait for the whole group under one shared
    /// `STOP_JOIN_LIMIT` (#576). `abort()` only lands at the task's next
    /// `.await`, and a task inside a synchronous call must not stall the
    /// supervision loop — nor multiply the bound by the group size.
    async fn stop_agents(&mut self, names: &[String]) {
        let stopped = self.remove_agents(names).await;
        if stopped.is_empty() {
            return;
        }
        let names: Vec<String> = stopped.iter().map(|(name, _)| name.clone()).collect();
        let all_stopped = if stopped.len() == 1 {
            let (_, handle) = stopped.into_iter().next().unwrap();
            join_stopped(handle, STOP_JOIN_LIMIT).await
        } else {
            tokio::time::timeout(STOP_JOIN_LIMIT, async {
                for (_, handle) in stopped {
                    let _ = handle.await;
                }
            })
            .await
            .is_ok()
        };
        if !all_stopped {
            eprintln!(
                "[warden] {}: agents {:?} did not all stop within {:?}; continuing \
                 without waiting for them",
                self.warden.decl.name.node, names, STOP_JOIN_LIMIT,
            );
        }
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

    /// The main monitoring loop.
    /// Watches for agent crashes (JoinHandle completion) and stuck signals.
    /// Returns when all agents have exited normally or escalation is triggered.
    pub async fn run(&mut self) -> Result<(), RuntimeError> {
        let mut overflow_rx = match self.overflow_rx.clone() {
            Some(rx) => rx,
            None => self.event_bus.read().await.overflow_watch(),
        };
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
                                self.stop_agents_terminal(&names, "inbox-overflow").await;
                                self.update_shared_snapshot().await;
                                return Err(runtime_err);
                            }
                            if matches!(
                                &runtime_err,
                                RuntimeError::Storage { .. }
                                    | RuntimeError::DuplicateAgentState { .. }
                            ) {
                                let names: Vec<String> = self.agents.keys().cloned().collect();
                                self.stop_agents_terminal(&names, "storage").await;
                                self.update_shared_snapshot().await;
                                return Err(runtime_err);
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
                // Check for agent signals (stuck, timeout, hallucination, budget)
                signal = self.signal_rx.recv() => {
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
                            self.stop_agents(&names).await;
                            self.update_shared_snapshot().await;
                            break;
                        }
                        // Nested wrappers never unwrap again (#679).
                        AgentSignal::From { .. } => {}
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

    /// A refused spawn caused by a stopped owner is the stop, not a failure.
    fn is_stop_refusal(&self, err: &RuntimeError) -> bool {
        matches!(err, RuntimeError::FlowError(message) if message == SPAWN_REFUSED)
            && self
                .run_owner
                .as_ref()
                .is_some_and(|owner| owner.is_stopped())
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
                self.stop_agent(&agent_name).await;
                if self.blueprints.contains_key(&agent_name) {
                    match self.spawn_one(&agent_name).await {
                        Ok(identity) => restarts.push(RestartRecord {
                            agent_name: agent_name.clone(),
                            identity,
                            cause: action.failure_type.as_str(),
                            retry_count: action.retry_count,
                        }),
                        Err(err) if self.is_stop_refusal(&err) => return Ok(()),
                        Err(err) => return Err(err),
                    }
                }
                if let Err(err) = self
                    .apply_scope(action.scope, &agent_name, &mut restarts)
                    .await
                {
                    self.publish_restarts(&restarts).await;
                    return Err(err);
                }
                self.publish_restarts(&restarts).await;
            }
            WardResponse::Escalate => {
                // Graceful degradation: stop the agent but continue running.
                // The wiki serves deterministic endpoints while the agent is degraded.
                let identity = self.lineage.get(&agent_name).cloned();
                self.stop_agent(&agent_name).await;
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
                self.stop_agents(&other_names).await;
                for name in other_names {
                    match self.spawn_one(&name).await {
                        Ok(identity) => restarts.push(RestartRecord {
                            agent_name: name,
                            identity,
                            cause: "scope",
                            retry_count: 0,
                        }),
                        Err(err) if self.is_stop_refusal(&err) => return Ok(()),
                        Err(err) => return Err(err),
                    }
                }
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
    // at once, before queued signals, which then become stale. Every round
    // scans all finished agents so an error is not hidden behind a waiting
    // clean exit in map order. Reading a result does not consume the handle;
    // a waiting clean exit gets a fresh handle with the same result, and stays
    // in the map so `origin_checked` still sees the instance.
    loop {
        let finished: Vec<String> = agents
            .iter()
            .filter(|(_, agent)| agent.handle.is_finished())
            .map(|(name, _)| name.clone())
            .collect();
        let mut clean_waiting: Option<String> = None;
        for name in finished {
            let result = {
                let agent = agents.get_mut(&name).unwrap();
                poll_fn(|cx| Pin::new(&mut agent.handle).poll(cx)).await
            };
            if matches!(&result, Ok(Ok(()))) {
                agents.get_mut(&name).unwrap().handle =
                    tokio::spawn(async { Ok::<(), RuntimeError>(()) });
                if clean_waiting.is_none() {
                    clean_waiting = Some(name);
                }
            } else {
                let agent = agents.remove(&name).unwrap();
                return (name, agent.instance_id, result);
            }
        }
        if let Some(name) = clean_waiting {
            if signal_tx.capacity() == signal_tx.max_capacity() {
                let agent = agents.remove(&name).unwrap();
                return (name, agent.instance_id, Ok(Ok(())));
            }
        }
        // None finished yet, yield and try again
        tokio::task::yield_now().await;
    }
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
}
