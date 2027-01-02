// FORGE system runtime — issue #87
// Orchestration root: interprets SystemDecl bindings and wiring,
// creates shared infrastructure, spawns initial agents, and
// wires event routing between them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use serde::Serialize;

use crate::ast::*;
use crate::config::SystemConfig;
use crate::llm::registry::ProviderRegistry;
use crate::runtime::agent::{
    declaration_has_shared_state, validate_stored_agent_state, AgentProcess, AgentSignal,
    LiveStateClaim,
};
use crate::runtime::agent_lifecycle::AgentLifecycle;
use crate::runtime::clock::{Clock, SharedClock, SystemClock};
use crate::runtime::event_bus::{EventBus, SharedEventBus};
use crate::runtime::executor::{RunRecord, RuntimeError};
use crate::runtime::instance_registry::{
    detached_terminal, InstanceRegistry, SharedInstanceRegistry,
};
use crate::runtime::task_owner::{spawn_refused, RunOwner};
use crate::runtime::wake_service::{
    BudgetQuery, ScheduleRegistration, WakeService, WakeServiceConfig,
};
use crate::runtime::warded::{AgentBlueprint, SharedWardenSnapshots, WardedRuntime};
use crate::tracer::Tracer;

/// Bound for the whole stop of remaining system work on a terminal error.
const SHUTDOWN_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

type WardedHandle = (
    mpsc::Sender<AgentSignal>,
    JoinHandle<Result<(), RuntimeError>>,
);

/// The stop request for one `SystemRuntime` (#643).
#[derive(Clone)]
pub struct SystemShutdownHandle(watch::Sender<Option<tokio::time::Instant>>);

impl SystemShutdownHandle {
    pub(crate) fn new() -> Self {
        let (deadline, _) = watch::channel(None);
        Self(deadline)
    }

    /// Ask the system to stop by `deadline`; later calls keep the first one.
    pub fn request_stop(&self, deadline: tokio::time::Instant) {
        self.0.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(deadline);
                true
            } else {
                false
            }
        });
    }

    fn subscribe(&self) -> watch::Receiver<Option<tokio::time::Instant>> {
        self.0.subscribe()
    }
}

/// Aborts a system's spawned tasks if its start future is dropped.
struct AbortTasks(Vec<tokio::task::AbortHandle>);

impl Drop for AbortTasks {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// Start progress of a serving system (#615): `Starting` until every initial
/// agent has taken over its stored state, then `Ready`; a fatal state error
/// before that is `Failed`.
#[derive(Debug, Clone)]
pub enum SystemStart {
    Starting,
    Ready,
    Failed(RuntimeError),
}

/// Everything the single stop path needs, kept outside the run future so
/// dropping that future at any await loses no handle (#643).
struct RunState {
    gate_tx: watch::Sender<bool>,
    gate_rx: watch::Receiver<bool>,
    wake_handle: Option<crate::runtime::wake_service::WakeServiceHandle>,
    warded_handles: Vec<WardedHandle>,
    detached_finished: VecDeque<JoinHandle<Result<(), RuntimeError>>>,
    detached_results: VecDeque<Result<Result<(), RuntimeError>, tokio::task::JoinError>>,
    abort_on_drop: AbortTasks,
}

impl RunState {
    fn new() -> Self {
        let (gate_tx, gate_rx) = watch::channel(false);
        Self {
            gate_tx,
            gate_rx,
            wake_handle: None,
            warded_handles: Vec::new(),
            detached_finished: VecDeque::new(),
            detached_results: VecDeque::new(),
            abort_on_drop: AbortTasks(Vec::new()),
        }
    }
}

/// Await the finished detached handles, then record their results under the
/// registry lock. Never waits for the lock: when it is taken, the results stay
/// queued in `RunState` and `None` is returned for the next round (#844).
async fn record_detached_results<'a>(
    registry: &'a SharedInstanceRegistry,
    state: &mut RunState,
    owner: &RunOwner,
    log_ordinary_for: Option<&str>,
) -> Option<tokio::sync::RwLockWriteGuard<'a, InstanceRegistry>> {
    while let Some(handle) = state.detached_finished.front_mut() {
        let result = (&mut *handle).await;
        state.detached_finished.pop_front();
        state.detached_results.push_back(result);
    }
    let mut registry = registry.try_write().ok()?;
    while let Some(result) = state.detached_results.pop_front() {
        if let Some(system) = log_ordinary_for {
            if let Ok(Err(ref e)) = result {
                if !detached_terminal(e) {
                    eprintln!("system '{system}': detached agent failed: {e}");
                }
            }
        }
        registry.record_detached_result(Some(owner), result);
    }
    Some(registry)
}

fn pending_shutdown(
    rx: &watch::Receiver<Option<tokio::time::Instant>>,
) -> Option<tokio::time::Instant> {
    *rx.borrow()
}

async fn wait_shutdown(
    rx: &mut watch::Receiver<Option<tokio::time::Instant>>,
) -> tokio::time::Instant {
    loop {
        if let Some(deadline) = pending_shutdown(rx) {
            return deadline;
        }
        if rx.changed().await.is_err() {
            return tokio::time::Instant::now();
        }
    }
}

/// Shared map of agent name → signal sender for failure injection (issue #143).
pub type SharedSignalSenders = Arc<tokio::sync::RwLock<HashMap<String, mpsc::Sender<AgentSignal>>>>;

// ── Introspection Snapshot ─────────────────────────────────────────────────

/// Static topology snapshot for introspection (issue #139).
#[derive(Debug, Clone, Serialize)]
pub struct TopologySnapshot {
    pub system_name: String,
    pub bindings: Vec<(String, String)>,
    pub wiring: Vec<Vec<String>>,
}

// ── SystemRuntime ────────────────────────────────────────────────────────────

/// A running agent managed directly by the system (no warden supervision).
struct UnsupervisedAgent {
    handle: JoinHandle<Result<(), RuntimeError>>,
    instance_id: Uuid,
}

/// The system runtime: orchestrates agent spawning, warden supervision,
/// and event routing based on a system declaration.
pub struct SystemRuntime {
    name: String,
    bindings: Vec<(String, String)>, // (alias, agent_decl_name)
    wiring: Vec<Vec<String>>,        // parsed compose chains as alias sequences
    event_bus: SharedEventBus,
    instance_registry: SharedInstanceRegistry,
    storage: Option<crate::runtime::storage::SharedStorage>,
    /// The starting `forge run`'s record (#550). `None` — a system started
    /// outside `forge run` (`serve`) — keeps each agent's private buffers.
    run_record: Option<RunRecord>,
    blueprints: HashMap<String, AgentBlueprint>,
    warded_runtimes: Vec<WardedRuntime>,
    unsupervised_blueprints: Vec<String>, // aliases not covered by any warden
    unsupervised_agents: HashMap<String, UnsupervisedAgent>,
    max_agents: Option<usize>,
    inbox_capacity: usize,
    tracer: Option<Tracer>,
    clock: Option<SharedClock>,
    budget_query: Option<BudgetQuery>,
    /// Lazily-built shared lifecycle (issue #334): both `start()` and external
    /// callers (HTTP server / correlation driver) must share the same instance
    /// so that rehydrated agents register in one `InstanceRegistry`.
    agent_lifecycle: Option<Arc<AgentLifecycle>>,
    /// Owns admission, instance ids and tracked tasks for this system run (#613, #640).
    run_owner: RunOwner,
    /// External stop request (#643).
    shutdown: SystemShutdownHandle,
    /// Keep consuming results for the lifetime of an HTTP server (#632).
    serve_lifetime: bool,
    /// Start progress for a serving process (#615).
    start_tx: watch::Sender<SystemStart>,
    #[cfg(test)]
    monitor_rounds: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    idle_signal: watch::Sender<u64>,
}

impl SystemRuntime {
    /// Build a SystemRuntime from a SystemDecl and the full program.
    pub fn new(
        system_decl: &SystemDecl,
        program: &Program,
        providers: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        config: Option<&SystemConfig>,
    ) -> Result<Self, RuntimeError> {
        Self::new_inner(system_decl, program, providers, tracer, config, None)
    }

    /// Build with an optional skill executor for agent blueprints (#276).
    pub fn new_with_skills(
        system_decl: &SystemDecl,
        program: &Program,
        providers: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        config: Option<&SystemConfig>,
        skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    ) -> Result<Self, RuntimeError> {
        Self::new_inner(
            system_decl,
            program,
            providers,
            tracer,
            config,
            skill_executor,
        )
    }

    fn new_inner(
        system_decl: &SystemDecl,
        program: &Program,
        providers: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
        config: Option<&SystemConfig>,
        skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    ) -> Result<Self, RuntimeError> {
        let name = system_decl.name.node.clone();

        // Collect agent and states declarations from the program
        let mut agent_decls: HashMap<String, AgentDecl> = HashMap::new();
        let mut states_decls: HashMap<String, StatesDecl> = HashMap::new();
        let mut warden_decls: Vec<WardenDecl> = Vec::new();

        for item in &program.items {
            match &item.node {
                TopLevel::Agent(a) => {
                    agent_decls.insert(a.name.node.clone(), a.as_ref().clone());
                }
                TopLevel::States(s) => {
                    states_decls.insert(s.name.node.clone(), s.clone());
                }
                TopLevel::Warden(w) => {
                    warden_decls.push(w.clone());
                }
                _ => {}
            }
        }

        // Resolve bindings: alias → agent declaration name
        let mut bindings = Vec::new();
        for binding in &system_decl.bindings {
            let alias = &binding.node.alias;
            let target = &binding.node.target;
            if !agent_decls.contains_key(target) {
                return Err(RuntimeError::Unsupported(format!(
                    "system '{}': binding '{}' references unknown agent '{}'",
                    name, alias, target
                )));
            }
            bindings.push((alias.clone(), target.clone()));
        }

        // Build blueprints for each bound agent
        let mut blueprints = HashMap::new();
        for (alias, target) in &bindings {
            let agent_decl = &agent_decls[target];
            let states = agent_decl
                .lifecycle
                .as_ref()
                .and_then(|lc| states_decls.get(&lc.node))
                .cloned();

            blueprints.insert(
                alias.clone(),
                AgentBlueprint {
                    decl: agent_decl.clone(),
                    states,
                    program: program.clone(),
                    registry: providers.clone(),
                    tracer: tracer.clone(),
                    skill_executor: skill_executor.clone(),
                    source: None,
                },
            );
        }

        // Parse wiring expressions into alias chains
        let wiring = Self::parse_wiring(&system_decl.wiring)?;

        let inbox_capacity = config
            .map(SystemConfig::inbox_capacity_or_default)
            .unwrap_or(crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY);

        // Create shared infrastructure
        let event_bus: SharedEventBus = Arc::new(tokio::sync::RwLock::new(
            EventBus::new_with_capacity(tracer.clone(), inbox_capacity),
        ));
        let registry = InstanceRegistry::new();
        let instance_registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(registry));

        // Discover which agents are covered by wardens
        let binding_targets: HashMap<&str, &str> = bindings
            .iter()
            .map(|(a, t)| (t.as_str(), a.as_str()))
            .collect();

        let mut supervised_aliases: HashSet<String> = HashSet::new();
        let mut warded_runtimes = Vec::new();

        for warden_decl in warden_decls {
            // Check if this warden manages any agents in our system bindings
            let manages_system_agents = warden_decl
                .manages
                .iter()
                .any(|m| binding_targets.contains_key(m.node.as_str()));

            if manages_system_agents {
                for managed in &warden_decl.manages {
                    if let Some(alias) = binding_targets.get(managed.node.as_str()) {
                        supervised_aliases.insert(alias.to_string());
                    }
                }

                let mut warded = WardedRuntime::with_shared_infrastructure(
                    warden_decl,
                    program,
                    providers.clone(),
                    tracer.clone(),
                    event_bus.clone(),
                    instance_registry.clone(),
                    skill_executor.clone(),
                );
                warded.set_inbox_capacity(inbox_capacity);
                warded_runtimes.push(warded);
            }
        }

        // Unsupervised agents: those in bindings but not covered by any warden
        let unsupervised_blueprints: Vec<String> = bindings
            .iter()
            .filter(|(alias, _)| !supervised_aliases.contains(alias))
            .map(|(alias, _)| alias.clone())
            .collect();

        let max_agents = config.and_then(|c| c.max_agents);
        #[cfg(test)]
        let (idle_signal, _) = watch::channel(0u64);
        let (start_tx, _) = watch::channel(SystemStart::Starting);

        Ok(Self {
            name,
            bindings,
            wiring,
            event_bus,
            instance_registry,
            storage: None,
            run_record: None,
            blueprints,
            warded_runtimes,
            unsupervised_blueprints,
            unsupervised_agents: HashMap::new(),
            max_agents,
            inbox_capacity,
            tracer,
            clock: None,
            budget_query: None,
            agent_lifecycle: None,
            run_owner: RunOwner::new(),
            shutdown: SystemShutdownHandle::new(),
            serve_lifetime: false,
            start_tx,
            #[cfg(test)]
            monitor_rounds: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            idle_signal,
        })
    }

    /// Ask a running system to stop through this handle (#643).
    pub fn shutdown_handle(&self) -> SystemShutdownHandle {
        self.shutdown.clone()
    }

    pub fn with_shutdown_handle(mut self, handle: SystemShutdownHandle) -> Self {
        self.shutdown = handle;
        self
    }

    /// Observe this system's start progress (#615). Call before `.start()`.
    pub fn start_status(&self) -> watch::Receiver<SystemStart> {
        self.start_tx.subscribe()
    }

    fn mark_start_ready(&self) {
        self.start_tx.send_if_modified(|status| {
            if matches!(status, SystemStart::Starting) {
                *status = SystemStart::Ready;
                true
            } else {
                false
            }
        });
    }

    fn mark_start_failed(&self, error: &RuntimeError) {
        self.start_tx.send_if_modified(|status| {
            if matches!(status, SystemStart::Starting) {
                *status = SystemStart::Failed(error.clone());
                true
            } else {
                false
            }
        });
    }

    /// Stay alive after every agent exits so wakes under `forge serve` keep a
    /// result consumer until the server stops (#632). Call before `.start()`.
    pub fn with_serve_lifetime(mut self) -> Self {
        self.serve_lifetime = true;
        self
    }

    /// Build (or return the cached) shared `AgentLifecycle`. External callers
    /// (HTTP server / CorrelationDriver, issue #334) use this to share a
    /// single lifecycle with the internal `start()` dispatch path so that
    /// rehydrated agents register in one `InstanceRegistry`.
    pub fn ensure_lifecycle(&mut self) -> Arc<AgentLifecycle> {
        if let Some(ref lc) = self.agent_lifecycle {
            return lc.clone();
        }
        let warden_wakes = self
            .warded_runtimes
            .iter()
            .flat_map(|warded| {
                let tx = warded.wake_sender();
                warded
                    .managed_agent_names()
                    .into_iter()
                    .map(move |name| (name, tx.clone()))
            })
            .collect();
        let mut lc = AgentLifecycle::new(
            Arc::new(self.blueprints.clone()),
            self.instance_registry.clone(),
            self.event_bus.clone(),
            self.storage.clone(),
            self.max_agents,
        )
        .with_inbox_capacity(self.inbox_capacity)
        .with_run_owner(self.run_owner.clone())
        .with_warden_wakes(warden_wakes);
        if let Some(tracker) = self
            .run_record
            .as_ref()
            .and_then(|record| record.cost_tracker.as_ref())
        {
            lc = lc.with_cost_tracker(tracker.clone());
        }
        let lc = Arc::new(lc);
        self.agent_lifecycle = Some(lc.clone());
        lc
    }

    /// Build a `CorrelationDriver` from declared `correlate on Event.field`
    /// blocks (issue #334). Returns `None` when no agent declares any.
    pub fn build_correlation_driver(
        &self,
    ) -> Option<crate::runtime::correlation_driver::CorrelationDriver> {
        use crate::ast::ScheduleMode;
        use crate::runtime::correlation_driver::{CorrelationDriver, CorrelationRegistration};
        let mut regs: Vec<CorrelationRegistration> = Vec::new();
        for bp in self.blueprints.values() {
            // Use the agent declaration name as the storage-key prefix so it
            // matches what `agent.rs` writes during the atomic memory persist.
            // System binding alias is not visible to the agent process — only
            // decl.name reaches the write path.
            for corr in &bp.decl.correlates {
                regs.push(CorrelationRegistration {
                    agent_alias: bp.decl.name.node.clone(),
                    event_type: corr.node.event_type.node.clone(),
                    field_name: corr.node.field_name.node.clone(),
                    mode: corr
                        .node
                        .mode
                        .as_ref()
                        .map(|m| m.node)
                        .unwrap_or(ScheduleMode::Wake),
                    emit: corr.node.emit.as_ref().map(|e| e.node.clone()),
                });
            }
        }
        if regs.is_empty() {
            return None;
        }
        let storage = self.storage.clone()?;
        Some(CorrelationDriver::new(storage, regs))
    }

    /// Build a `WebhookDriver` from declared `webhook TRIGGER` blocks
    /// (issue #335). Returns `None` when no agent declares any.
    ///
    /// Skips blocks with missing `mode:` or `emit:` — those should have been
    /// surfaced as errors by `webhook_checker` before this runs.
    pub fn build_webhook_driver(&self) -> Option<crate::runtime::webhook_driver::WebhookDriver> {
        use crate::runtime::webhook_driver::{WebhookDriver, WebhookRegistration};
        let mut regs: Vec<WebhookRegistration> = Vec::new();
        for bp in self.blueprints.values() {
            for wh in &bp.decl.webhooks {
                let (Some(mode_sp), Some(emit_sp)) = (&wh.node.mode, &wh.node.emit) else {
                    continue;
                };
                regs.push(WebhookRegistration {
                    agent: bp.decl.name.node.clone(),
                    trigger: wh.node.name.node.clone(),
                    mode: mode_sp.node,
                    emit_event: emit_sp.node.clone(),
                });
            }
        }
        if regs.is_empty() {
            return None;
        }
        Some(WebhookDriver::new(regs))
    }

    /// Declaration names bound by this system's `use` block.
    pub(crate) fn bound_agent_declarations(&self) -> impl Iterator<Item = &str> {
        self.bindings.iter().map(|(_, target)| target.as_str())
    }

    /// Override the wall-clock source used by WakeService. Defaults to
    /// `SystemClock`. Tests and replay harnesses inject `MockClock` /
    /// `RecordedClock` to control firing cadence deterministically.
    pub fn with_clock(mut self, clock: SharedClock) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Carry source text into every system agent and warden restart (#821).
    pub fn with_source(mut self, source: Option<crate::runtime::executor::SourceFiles>) -> Self {
        for blueprint in self.blueprints.values_mut() {
            blueprint.source = source.clone();
        }
        for warded in &mut self.warded_runtimes {
            warded.set_source(source.clone());
        }
        self
    }

    /// Inject a budget gate hook. Returns `Some(reason)` to skip a schedule
    /// fire (emitting `schedule_skipped_budget`), `None` to proceed. Defaults
    /// to no-op (all fires proceed).
    pub fn with_budget_query(mut self, q: BudgetQuery) -> Self {
        self.budget_query = Some(q);
        self
    }

    /// Build a static topology snapshot (call before start()).
    pub fn topology_snapshot(&self) -> TopologySnapshot {
        TopologySnapshot {
            system_name: self.name.clone(),
            bindings: self.bindings.clone(),
            wiring: self.wiring.clone(),
        }
    }

    /// Attach shared warden snapshot handles to all warded runtimes.
    pub fn with_shared_warden_snapshots(mut self, snaps: SharedWardenSnapshots) -> Self {
        self.warded_runtimes = self
            .warded_runtimes
            .into_iter()
            .map(|wr| wr.with_shared_snapshots(snaps.clone()))
            .collect();
        self
    }

    /// Replace event bus and instance registry with pre-existing shared instances.
    /// Call BEFORE `.start()` to share infrastructure with the HTTP server.
    pub fn with_shared_infrastructure(
        mut self,
        event_bus: SharedEventBus,
        instance_registry: SharedInstanceRegistry,
    ) -> Self {
        self.event_bus = event_bus.clone();
        self.instance_registry = instance_registry.clone();
        for wr in &mut self.warded_runtimes {
            wr.set_event_bus(event_bus.clone());
            wr.set_instance_registry(instance_registry.clone());
        }
        self
    }

    /// Inject shared storage so system agents can use data.store/data.get.
    pub fn with_shared_storage(mut self, storage: crate::runtime::storage::SharedStorage) -> Self {
        self.storage = Some(storage.clone());
        for wr in &mut self.warded_runtimes {
            wr.set_storage(storage.clone());
        }
        self
    }

    /// Hand the starting run's observable record (#550) to every agent this
    /// system spawns, supervised and unsupervised, so their `say` lines land in
    /// `data.output` (and stdout stays clean under `--json`) and their LLM
    /// spend counts toward the run. Call before `.start()`.
    pub fn with_run_record(
        mut self,
        output: Arc<Mutex<Vec<String>>>,
        stdout_echo: bool,
        cost_tracker: Option<crate::llm::cost_tracker::CostTracker>,
    ) -> Self {
        let record = RunRecord {
            output,
            stdout_echo,
            cost_tracker,
        };
        for wr in &mut self.warded_runtimes {
            wr.set_run_record(record.clone());
        }
        self.run_record = Some(record);
        self
    }

    /// Share the run owner created before startup session resume (#753).
    pub fn with_run_owner(mut self, owner: RunOwner) -> Self {
        self.run_owner = owner;
        self
    }

    /// Parse wiring compose expressions into alias chains.
    /// `a >> b >> c` becomes `["a", "b", "c"]`.
    fn parse_wiring(exprs: &[Spanned<Expr>]) -> Result<Vec<Vec<String>>, RuntimeError> {
        let mut chains = Vec::new();
        for expr in exprs {
            let chain = Self::extract_compose_chain(&expr.node)?;
            if chain.len() >= 2 {
                chains.push(chain);
            }
        }
        Ok(chains)
    }

    /// Recursively extract identifiers from a compose expression.
    fn extract_compose_chain(expr: &Expr) -> Result<Vec<String>, RuntimeError> {
        match expr {
            Expr::Compose(parts) => {
                let mut chain = Vec::new();
                for part in parts {
                    chain.extend(Self::extract_compose_chain(&part.node)?);
                }
                Ok(chain)
            }
            Expr::Ident(name) => Ok(vec![name.clone()]),
            other => Err(RuntimeError::Unsupported(format!(
                "system wiring: unsupported expression in compose chain: {:?}",
                other
            ))),
        }
    }

    /// Set up event routing based on wiring chains.
    /// For chain [a, b, c]: events from a are forwarded to b, events from b forwarded to c.
    /// Uses the EventBus routing table so forwarding happens inline during publish().
    async fn setup_routing(&self) -> Result<(), RuntimeError> {
        let mut bus_guard = self.event_bus.write().await;

        for chain in &self.wiring {
            for window in chain.windows(2) {
                let source_alias = &window[0];
                let target_alias = &window[1];

                // Resolve agent names from aliases
                let source_agent = self
                    .bindings
                    .iter()
                    .find(|(a, _)| a == source_alias)
                    .map(|(_, t)| t.clone())
                    .ok_or_else(|| {
                        RuntimeError::Unsupported(format!(
                            "system '{}': wiring references unknown alias '{}'",
                            self.name, source_alias
                        ))
                    })?;

                let target_agent = self
                    .bindings
                    .iter()
                    .find(|(a, _)| a == target_alias)
                    .map(|(_, t)| t.clone())
                    .ok_or_else(|| {
                        RuntimeError::Unsupported(format!(
                            "system '{}': wiring references unknown alias '{}'",
                            self.name, target_alias
                        ))
                    })?;

                bus_guard.add_route(&source_agent, &target_agent);
            }
        }

        Ok(())
    }

    /// Spawn an unsupervised agent by alias.
    async fn spawn_unsupervised(
        &mut self,
        alias: &str,
        start_gate: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), RuntimeError> {
        let blueprint = self.blueprints.get(alias).ok_or_else(|| {
            RuntimeError::Unsupported(format!("no blueprint for alias '{}'", alias))
        })?;

        // Enforce max_agents limit
        if let Some(max) = self.max_agents {
            let current_count = self.instance_registry.read().await.active_count();
            if current_count >= max {
                return Err(RuntimeError::Unsupported(format!(
                    "system '{}': max_agents limit ({}) reached",
                    self.name, max
                )));
            }
        }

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

        let mut process = AgentProcess::new(
            blueprint.decl.clone(),
            blueprint.states.as_ref(),
            blueprint.registry.clone(),
            blueprint.tracer.clone(),
            blueprint.program.clone(),
            self.storage.clone(),
            Some(self.instance_registry.clone()),
            None,
        )
        .with_inbox_capacity(self.inbox_capacity);
        if let Some(source) = blueprint.source.clone() {
            process = process.with_source_files(Some(source));
        }
        if let Some(claim) = live_claim {
            process = process.with_live_claim(claim);
        }
        if let Some(err) = process.take_startup_error() {
            return Err(err);
        }

        // Write into the starting run's record (#550) — same buffer, echo and
        // cost tracker as `fn main` and spawned children.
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

        process = process.with_start_gate(start_gate.clone());

        // Admission (#640 decision 5 and 6): identity before subscription, then
        // the registry write guard, then the bus write guard, then subscribe,
        // register, own and spawn with no suspension point after the guards.
        let instance_id = process.identity().instance_id;
        let process_state = process.process_state();
        let owner = self.run_owner.clone();
        process = process.with_identity_token().with_run_owner(owner.clone());
        let context_ref = process.context().clone();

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
            &blueprint.decl.name.node,
            Some(alias),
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
        drop(bus_guard);
        drop(registry);

        self.unsupervised_agents.insert(
            alias.to_string(),
            UnsupervisedAgent {
                handle,
                instance_id,
            },
        );

        Ok(())
    }

    /// Start the system: spawn all agents, set up routing, and monitor until completion.
    /// Under a server (`serve_lifetime`) the monitor stays until a stop request;
    /// otherwise it ends when the agents end. Only the terminal runtime-error
    /// path rejects later wakes through the shared lifecycle; normal completion
    /// leaves it open.
    pub async fn start(mut self) -> Result<(), RuntimeError> {
        let lifecycle = self.ensure_lifecycle();
        self.start_runtime(lifecycle).await
    }

    async fn start_runtime(mut self, lifecycle: Arc<AgentLifecycle>) -> Result<(), RuntimeError> {
        let mut shutdown = self.shutdown.subscribe();
        let mut state = RunState::new();
        let outcome: Result<Result<(), RuntimeError>, tokio::time::Instant> = {
            let mut inner = Box::pin(self.run_until_done(&lifecycle, &mut state));
            // A request when an error is not yet noticed counts as the stop (contract 1).
            tokio::select! {
                biased;
                deadline = wait_shutdown(&mut shutdown) => Err(deadline),
                result = &mut inner => Ok(result),
            }
        };
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                let deadline = tokio::time::Instant::now() + SHUTDOWN_JOIN_LIMIT;
                self.stop_system_work(&mut state, deadline).await;
                if crate::runtime::executor::is_fatal_state_error(&e) {
                    self.mark_start_failed(&e);
                }
                Err(e)
            }
            Err(deadline) => {
                self.stop_system_work(&mut state, deadline).await;
                Ok(())
            }
        }
    }

    /// Run the system until all agents and detached spawns have ended, or
    /// until a terminal error. The outer `start_runtime` owns the stop, so an
    /// error is only returned here; dropping this future at any await leaves
    /// every handle in `RunState` (#643).
    async fn run_until_done(
        &mut self,
        lifecycle: &Arc<AgentLifecycle>,
        state: &mut RunState,
    ) -> Result<(), RuntimeError> {
        let event_bus = self.event_bus.clone();
        let mut overflow_rx = event_bus.read().await.overflow_watch();
        self.validate_storage_state()?;
        eprintln!("system '{}': starting", self.name);

        // Set up event routing from wiring chains
        self.setup_routing().await?;

        // Two-phase startup (#545): every agent subscribes first (both spawn
        // paths register subscriptions before `tokio::spawn`), and only then
        // does `on start` run — so a start emit reaches the whole system
        // regardless of binding order.

        // Spawn supervised agents via warded runtimes
        for warded in &mut self.warded_runtimes {
            warded.set_run_owner(self.run_owner.clone());
            warded.set_start_gate(state.gate_rx.clone());
            warded.set_overflow_rx(overflow_rx.clone());
            warded.set_serve_lifetime(self.serve_lifetime);
            warded.set_max_agents(self.max_agents);
            warded.spawn_all().await?;
        }

        // Spawn unsupervised agents
        let unsupervised_aliases: Vec<String> = self.unsupervised_blueprints.clone();
        for alias in &unsupervised_aliases {
            self.spawn_unsupervised(alias, &state.gate_rx).await?;
        }

        // All subscriptions exist: open the gate. The sender lives until
        // `start()` returns, so a warden restart never blocks on a closed gate.
        let _ = state.gate_tx.send(true);
        self.mark_start_ready();

        let total_agents = self.bindings.len(); // all bound agents were spawned
        eprintln!(
            "system '{}': spawned {} agent(s), {} warden(s)",
            self.name,
            total_agents,
            self.warded_runtimes.len()
        );

        // Spawn the WakeService if any declared schedule exists and storage is
        // wired — schedules are durable and require the redb-backed ledger.
        // Must happen after agent spawn so subscribers are registered before
        // any fire lands on the bus.
        state.wake_handle = Self::spawn_wake_service(
            &self.blueprints,
            self.event_bus.clone(),
            self.storage.clone(),
            self.clock.clone(),
            self.tracer.clone(),
            self.budget_query.clone(),
            lifecycle.clone(),
        );
        if let Some(handle) = state.wake_handle.as_ref() {
            state.abort_on_drop.0.push(handle.join.abort_handle());
        }

        // Run all warded runtimes concurrently with unsupervised agent monitoring
        for mut warded in std::mem::take(&mut self.warded_runtimes) {
            let shutdown_tx = warded.signal_sender();
            let handle = tokio::spawn(async move { warded.run().await });
            state.abort_on_drop.0.push(handle.abort_handle());
            state.warded_handles.push((shutdown_tx, handle));
        }

        // Monitor until all agents have exited
        let mut cleanup_deadline: Option<tokio::time::Instant> = None;
        let mut serve_idle_logged = false;
        loop {
            #[cfg(test)]
            self.monitor_rounds
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let overflow = overflow_rx.borrow().clone();
            if let Some(e) = overflow {
                return Err(e);
            }
            // Check unsupervised agents
            let mut finished = Vec::new();
            for (alias, agent) in &self.unsupervised_agents {
                if agent.handle.is_finished() {
                    finished.push(alias.clone());
                }
            }
            for alias in &finished {
                let Some(instance_id) = self.unsupervised_agents.get(alias).map(|a| a.instance_id)
                else {
                    continue;
                };
                // The lock is taken: leave the agent in the map and retry on
                // the next round, keeping its finished handle (and any terminal
                // error) intact for that retry.
                let Ok(mut registry) = self.instance_registry.try_write() else {
                    continue;
                };
                registry.unregister(&instance_id);
                drop(registry);
                if let Ok(mut bus) = self.event_bus.try_write() {
                    bus.unsubscribe_instance(&instance_id);
                } else {
                    // The bus is in use: do it later, without blocking here.
                    let bus = self.event_bus.clone();
                    let _ = self.run_owner.spawn_cleanup(async move {
                        bus.write().await.unsubscribe_instance(&instance_id);
                    });
                }
                self.run_owner.forget_instance(&instance_id);
                let result = match self.unsupervised_agents.get_mut(alias) {
                    Some(agent) => (&mut agent.handle).await,
                    None => continue,
                };
                self.unsupervised_agents.remove(alias);
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => match e {
                        e @ (RuntimeError::Storage { .. }
                        | RuntimeError::DuplicateAgentState { .. }
                        | RuntimeError::BudgetExceeded { .. }
                        | RuntimeError::InboxOverflow { .. }
                        | RuntimeError::Exit(_)) => {
                            return Err(e);
                        }
                        other => {
                            eprintln!(
                                "system '{}': unsupervised agent '{}' failed: {}",
                                self.name, alias, other
                            );
                        }
                    },
                    Err(e) => {
                        if !(e.is_cancelled() && self.run_owner.is_stopped()) {
                            eprintln!(
                                "system '{}': unsupervised agent '{}' panicked: {}",
                                self.name, alias, e
                            );
                        }
                    }
                }
            }

            // Check warded runtimes: await finished handles so a terminal
            // retry-limit error is not dropped.
            let mut finished_warded = Vec::new();
            for (i, (_, handle)) in state.warded_handles.iter().enumerate() {
                if handle.is_finished() {
                    finished_warded.push(i);
                }
            }
            for i in finished_warded.into_iter().rev() {
                let result = match state.warded_handles.get_mut(i) {
                    Some((_, handle)) => (&mut *handle).await,
                    None => continue,
                };
                state.warded_handles.remove(i);
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(e),
                    Err(join_err) => {
                        eprintln!(
                            "system '{}': warded runtime panicked: {join_err}",
                            self.name
                        );
                    }
                }
            }

            // All done? Detached spawns (#546) are fire-and-forget tasks, so
            // the system must also wait for every recorded child to finish
            // before it exits — a bound agent retiring says nothing about the
            // agents it spawned from its handlers.
            let (detached_error, system_done, changes) = match self.instance_registry.try_write() {
                Ok(mut registry) => 'check: {
                    let finished_detached = registry.take_detached_finished(Some(&self.run_owner));
                    drop(registry);
                    state.detached_finished.extend(finished_detached);
                    // Finished handles are awaited without the lock; each result
                    // is kept in RunState before recording so a dropped future
                    // loses no handle or result (#643). Never wait for the lock
                    // here: whoever holds it would hide a terminal warden error
                    // from this loop.
                    let log_ordinary = self.serve_lifetime.then_some(self.name.as_str());
                    let Some(mut registry) = record_detached_results(
                        &self.instance_registry,
                        state,
                        &self.run_owner,
                        log_ordinary,
                    )
                    .await
                    else {
                        break 'check (None, false, None);
                    };
                    let changes = self.serve_lifetime.then(|| registry.subscribe_changes());
                    let error = registry.take_detached_terminal_error(Some(&self.run_owner));
                    let detached_done = registry.detached_running(Some(&self.run_owner)) == 0
                        && !registry.has_finished_detached(Some(&self.run_owner));
                    let others_idle = error.is_none()
                        && detached_done
                        && self.unsupervised_agents.is_empty()
                        && state.warded_handles.is_empty();
                    // A later idle period gets a fresh deadline (#655): work
                    // that arrives mid-wait must not leave an expired deadline
                    // behind for it.
                    if !others_idle {
                        cleanup_deadline = None;
                        serve_idle_logged = false;
                    }
                    // Normal completion bounds the wait for the owner's cleanup
                    // tasks (#655): one deadline once every other part of the
                    // system is idle, then what is still running is reported
                    // instead of waited for.
                    let cleanup_running = self.run_owner.cleanup_running();
                    let cleanup_done = cleanup_running == 0
                        || (others_idle
                            && tokio::time::Instant::now()
                                >= *cleanup_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + SHUTDOWN_JOIN_LIMIT
                                }));
                    if others_idle
                        && cleanup_running > 0
                        && cleanup_done
                        && !(self.serve_lifetime && serve_idle_logged)
                    {
                        eprintln!(
                            "system '{}': completed with {} cleanup task(s) still running",
                            self.name, cleanup_running
                        );
                    }
                    let done = others_idle && cleanup_done;
                    if done && self.serve_lifetime && !serve_idle_logged {
                        serve_idle_logged = true;
                        eprintln!("system '{}': all agents exited", self.name);
                    }
                    let system_done = done && !self.serve_lifetime;
                    if system_done {
                        // Close under the same write guard as the final
                        // check (#624 decision 9): a wake tracking after this
                        // runs unobserved; one tracked before was consumed.
                        registry.close_detached(Some(&self.run_owner));
                    }
                    (error, system_done, changes)
                }
                Err(_) => (None, false, None),
            };
            if let Some(e) = detached_error {
                return Err(e);
            }
            if system_done {
                break;
            }

            if self.serve_lifetime && serve_idle_logged && self.run_owner.cleanup_running() == 0 {
                if let Some(mut changes) = changes {
                    #[cfg(test)]
                    self.idle_signal.send_modify(|generation| *generation += 1);
                    tokio::select! {
                        _ = changes.changed() => {}
                        _ = overflow_rx.changed() => {}
                    }
                    continue;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        self.drain_wake_service(state).await;
        let overflow = overflow_rx.borrow().clone();
        if let Some(e) = overflow {
            return Err(e);
        }

        eprintln!("system '{}': all agents exited", self.name);
        Ok(())
    }

    /// Reject invalid stored state and duplicate declarations before any agent
    /// spawns or writes (#601).
    fn validate_storage_state(&self) -> Result<(), RuntimeError> {
        let Some(storage) = self.storage.as_ref() else {
            return Ok(());
        };
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for (alias, target) in &self.bindings {
            if seen.insert(target.as_str(), alias.as_str()).is_some() {
                if let Some(bp) = self.blueprints.get(alias) {
                    match declaration_has_shared_state(storage, &bp.decl) {
                        Ok(true) => {
                            return Err(RuntimeError::DuplicateAgentState {
                                agent: bp.decl.name.node.clone(),
                            });
                        }
                        Ok(false) => {}
                        Err(err) => {
                            if let (Some(t), RuntimeError::Storage { key, .. }) =
                                (&self.tracer, &err)
                            {
                                t.storage_error(&bp.decl.name.node, key, &err.to_string());
                            }
                            return Err(err);
                        }
                    }
                }
            }
        }
        for bp in self.blueprints.values() {
            if let Err(err) = validate_stored_agent_state(storage, &bp.decl, bp.states.as_ref()) {
                if let (Some(t), RuntimeError::Storage { key, .. }) = (&self.tracer, &err) {
                    t.storage_error(&bp.decl.name.node, key, &err.to_string());
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Stop every remaining part of the system before returning from `start`:
    /// seal the run owner, ask wardens to shut down, stop owned work, then join
    /// the warden supervision loops and the wake service inside the one
    /// shutdown deadline. Before the start gate opens only owned work and
    /// unsupervised agents exist, so this same path is the partial-startup stop
    /// (#640 decision 16). Normal completion never calls this — it only drains
    /// the wake service (#640 decisions 12 and 16).
    async fn stop_system_work(&mut self, state: &mut RunState, deadline: tokio::time::Instant) {
        if let Some(lifecycle) = self.agent_lifecycle.as_ref() {
            lifecycle.terminate();
        }
        self.run_owner.seal();

        // Before anything else runs: a stopped run's wake service creates no
        // agent, so it is told to stop as soon as the owner is sealed (#655).
        // The bounded join below stays where it is.
        if let Some(handle) = state.wake_handle.as_ref() {
            handle.shutdown();
        }

        for (tx, _) in state.warded_handles.iter() {
            let _ = tokio::time::timeout_at(deadline, tx.send(AgentSignal::Shutdown)).await;
        }

        let outstanding = self
            .run_owner
            .stop(
                &self.instance_registry,
                Some(&self.event_bus),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await;
        self.unsupervised_agents.clear();

        // Terminal stop (#651): drop this owner's detached entry so a
        // handle tracked for it afterwards is dropped, not retained. Bounded
        // by the stop deadline, as `owner.stop`'s registry writes are: a
        // contended lock must not hold the stop past its limit.
        if let Ok(mut registry) =
            tokio::time::timeout_at(deadline, self.instance_registry.write()).await
        {
            registry.drop_detached(Some(&self.run_owner));
        }

        for (_, handle) in state.warded_handles.drain(..) {
            let abort = handle.abort_handle();
            if tokio::time::timeout_at(deadline, handle).await.is_err() {
                abort.abort();
            }
        }

        if let Some(handle) = state.wake_handle.take() {
            handle.shutdown();
            let abort = handle.join.abort_handle();
            match tokio::time::timeout_at(deadline, handle.join).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => eprintln!("system '{}': wake_service error: {e}", self.name),
                Ok(Err(e)) => eprintln!("system '{}': wake_service panicked: {e}", self.name),
                Err(_) => abort.abort(),
            }
        }
        state.detached_finished.clear();

        if outstanding > 0 {
            eprintln!(
                "system '{}': stopped with {} task(s) or instance(s) still outstanding",
                self.name, outstanding
            );
        }
    }

    /// Drain the WakeService cleanly on normal completion so its claim release
    /// lands on disk before the monitor returns. Normal completion does not seal
    /// the owner or reject later wakes (#640 decision 12).
    async fn drain_wake_service(&mut self, state: &mut RunState) {
        let Some(handle) = state.wake_handle.as_mut() else {
            return;
        };
        handle.shutdown();
        match (&mut handle.join).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("system '{}': wake_service error: {e}", self.name),
            Err(e) => eprintln!("system '{}': wake_service panicked: {e}", self.name),
        }
        state.wake_handle = None;
    }

    /// Gather declared schedules from the blueprints map and spawn a
    /// `WakeService` owning them. Returns `None` when there are no schedules
    /// declared or when no persistent storage is configured (schedules are
    /// required to be durable — in-memory schedules are rejected by design).
    fn spawn_wake_service(
        blueprints: &HashMap<String, AgentBlueprint>,
        event_bus: SharedEventBus,
        storage: Option<crate::runtime::storage::SharedStorage>,
        clock: Option<SharedClock>,
        tracer: Option<Tracer>,
        budget_query: Option<BudgetQuery>,
        lifecycle: Arc<AgentLifecycle>,
    ) -> Option<crate::runtime::wake_service::WakeServiceHandle> {
        let mut regs: Vec<ScheduleRegistration> = Vec::new();
        for (alias, bp) in blueprints {
            for spanned in &bp.decl.schedules {
                regs.push(ScheduleRegistration {
                    agent: alias.clone(),
                    schedule: spanned.node.clone(),
                });
            }
        }
        if regs.is_empty() {
            return None;
        }
        let Some(storage) = storage else {
            eprintln!(
                "wake_service: {} schedule(s) declared but no storage is configured — skipping",
                regs.len()
            );
            return None;
        };

        let clock: SharedClock = clock.unwrap_or_else(|| Arc::new(SystemClock) as Arc<dyn Clock>);
        let tracer = tracer.unwrap_or_default();
        let budget_query: BudgetQuery = budget_query.unwrap_or_else(|| Arc::new(|_| None));

        // Tick interval: 1s if any schedule requests precision: high, else 60s.
        let wants_high = regs.iter().any(|r| {
            r.schedule
                .precision
                .as_ref()
                .map(|p| matches!(p.node, crate::ast::Precision::High))
                .unwrap_or(false)
        });
        let mut config = WakeServiceConfig::default();
        if wants_high {
            config = config.with_tick_interval(std::time::Duration::from_secs(1));
        }

        let service = WakeService::new(
            regs,
            event_bus,
            storage,
            clock,
            tracer,
            budget_query,
            config,
        )
        .with_lifecycle(lifecycle);
        Some(service.spawn())
    }

    /// The run owner that tracks this system run's agents and tasks (#613, #640).
    pub fn run_owner(&self) -> &RunOwner {
        &self.run_owner
    }

    /// Get a reference to the shared event bus.
    pub fn event_bus(&self) -> &SharedEventBus {
        &self.event_bus
    }

    /// Get a reference to the shared instance registry.
    pub fn instance_registry(&self) -> &SharedInstanceRegistry {
        &self.instance_registry
    }

    /// Collect signal senders from all warded runtimes (issue #143).
    /// Must be called **before** `start()` consumes self.
    pub fn collect_signal_senders(&self) -> SharedSignalSenders {
        let mut map = HashMap::new();
        for warded in &self.warded_runtimes {
            let tx = warded.signal_sender();
            for agent_name in warded.managed_agent_names() {
                map.insert(agent_name, tx.clone());
            }
        }
        Arc::new(tokio::sync::RwLock::new(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn system_agent_depth_error_names_file_and_local_line() {
        // First file with a few lines, an empty file in between, then the
        // recursive `f` in lib.forge: the depth error must name lib.forge
        // and its own line, not a byte range into joined text.
        let sources: [(&str, &str); 3] = [
            (
                "entry.forge",
                "agent worker\n  on start\n    x = f(600)\n    say x\n\nsystem s\n  use\n    w: worker\n",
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
                TopLevel::System(s) => Some(s.clone()),
                _ => None,
            })
            .expect("system declaration");
        let registry = Arc::new(
            ProviderRegistry::from_config(crate::config::ForgeConfig::default_mock_config())
                .expect("mock registry"),
        );
        let mut runtime = SystemRuntime::new(&decl, &program, registry, None, None)
            .expect("system builds")
            .with_source(Some(std::sync::Arc::from(
                sources
                    .iter()
                    .map(|(name, text)| (Arc::from(*name), Arc::from(*text)))
                    .collect::<Vec<_>>(),
            )));
        let (gate_tx, gate_rx) = watch::channel(false);
        gate_tx.send(true).unwrap();
        runtime.spawn_unsupervised("w", &gate_rx).await.unwrap();
        let mut agent = runtime
            .unsupervised_agents
            .remove("w")
            .expect("agent spawned");
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), &mut agent.handle)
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

    /// #844: finished detached results are awaited without the registry lock
    /// and kept until the lock is free; after release each result is recorded
    /// once, including a terminal error.
    #[tokio::test(start_paused = true)]
    async fn detached_results_wait_for_the_registry_lock_without_blocking() {
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let mut state = RunState::new();
        let ok = tokio::spawn(async { Ok(()) });
        let terminal = tokio::spawn(async {
            Err::<(), RuntimeError>(RuntimeError::RetryLimitExceeded {
                warden: "boss".to_string(),
                agent: "worker".to_string(),
                retries: 1,
                window: "10s".to_string(),
            })
        });
        while !ok.is_finished() || !terminal.is_finished() {
            tokio::task::yield_now().await;
        }
        state.detached_finished.push_back(ok);
        state.detached_finished.push_back(terminal);

        let guard = registry.read().await;
        let queued = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            record_detached_results(&registry, &mut state, &owner, None),
        )
        .await;
        assert!(
            queued.is_ok(),
            "recording waited for the registry lock instead of keeping the results"
        );
        assert!(queued.unwrap().is_none());
        assert!(state.detached_finished.is_empty());
        assert_eq!(state.detached_results.len(), 2);
        drop(guard);

        let mut registry = record_detached_results(&registry, &mut state, &owner, None)
            .await
            .expect("the released lock records the queued results");
        assert!(state.detached_results.is_empty());
        let error = registry
            .take_detached_terminal_error(Some(&owner))
            .expect("the terminal error must be recorded");
        assert!(
            matches!(error, RuntimeError::RetryLimitExceeded { ref agent, .. } if agent == "worker"),
            "unexpected error: {error:?}"
        );
        assert!(
            registry
                .take_detached_terminal_error(Some(&owner))
                .is_none(),
            "the terminal error must be recorded once"
        );
    }

    const IDLE_RETIRE_SOURCE: &str = "\
agent worker
  on start
    retire

system idle_serve
  use
    w: worker
";

    fn parse_system(source: &str) -> (SystemDecl, Program) {
        let program = crate::parser::parse(source).expect("test source must parse");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::System(system) => Some(system.clone()),
                _ => None,
            })
            .expect("system declaration");
        (decl, program)
    }

    fn mock_providers() -> Arc<ProviderRegistry> {
        Arc::new(
            ProviderRegistry::from_config(crate::config::ForgeConfig::default_mock_config())
                .expect("mock provider registry"),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn serve_monitor_does_not_poll_while_idle() {
        let (decl, program) = parse_system(IDLE_RETIRE_SOURCE);
        let runtime = SystemRuntime::new(&decl, &program, mock_providers(), None, None)
            .expect("system builds")
            .with_serve_lifetime();
        let mut idle_rx = runtime.idle_signal.subscribe();
        let rounds = runtime.monitor_rounds.clone();
        let shutdown = runtime.shutdown_handle();
        let system = tokio::spawn(async move { runtime.start().await });

        tokio::time::timeout(std::time::Duration::from_secs(5), idle_rx.changed())
            .await
            .expect("serve monitor must reach its idle wait")
            .expect("idle signal closed");
        let idle_rounds = rounds.load(std::sync::atomic::Ordering::Relaxed);

        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            rounds.load(std::sync::atomic::Ordering::Relaxed),
            idle_rounds,
            "an idle serve monitor must not keep polling"
        );

        shutdown.request_stop(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), system)
            .await
            .expect("idle system must stop")
            .expect("system join");
        assert!(result.is_ok(), "system failed: {result:?}");
    }

    const SERVE_WAKE_SOURCE: &str = "\
event Init
  n: Number

event Flip
  n: Number

agent worker
  subscribe Init
  subscribe Flip
  on Init(n: Number)
    retire
  on Flip(n: Number)
    retire

agent starter
  on start
    emit Init(n: 1)

system serve_wake
  use
    w: worker
    s: starter
";

    #[tokio::test(start_paused = true)]
    async fn woken_agent_after_idle_is_observed_a_thousand_times() {
        let (decl, program) = parse_system(SERVE_WAKE_SOURCE);
        let mut runtime = SystemRuntime::new(&decl, &program, mock_providers(), None, None)
            .expect("system builds")
            .with_serve_lifetime();
        let lifecycle = runtime.ensure_lifecycle();
        let registry = runtime.instance_registry.clone();
        let owner = runtime.run_owner.clone();
        let mut idle_rx = runtime.idle_signal.subscribe();
        let shutdown = runtime.shutdown_handle();
        let system = tokio::spawn(async move { runtime.start().await });

        tokio::time::timeout(std::time::Duration::from_secs(10), idle_rx.changed())
            .await
            .expect("serve monitor must reach its idle wait")
            .expect("idle signal closed");
        assert!(owner.owned_instances().is_empty());

        let payload = crate::runtime::event_bus::EventPayload {
            event_name: "Flip".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields: HashMap::from([(
                "n".to_string(),
                crate::runtime::confidence::ConfidentValue::deterministic(
                    crate::runtime::confidence::Value::Number(1.0),
                ),
            )]),
        };
        for cycle in 0..1000 {
            let (_handle, guard) = lifecycle
                .rehydrate_or_spawn_for_publish("w")
                .await
                .unwrap_or_else(|err| panic!("cycle {cycle}: wake refused: {err:?}"));
            assert_eq!(guard.publish(&payload), 1, "cycle {cycle}: wake delivery");
            drop(guard);
            tokio::time::timeout(std::time::Duration::from_secs(10), idle_rx.changed())
                .await
                .unwrap_or_else(|_| panic!("cycle {cycle}: woken agent was not observed"))
                .expect("idle signal closed");
            assert!(
                owner.owned_instances().is_empty(),
                "cycle {cycle}: owned id left behind"
            );
            assert!(
                registry.read().await.find_by_name("worker").is_empty(),
                "cycle {cycle}: worker entry left behind"
            );
        }
        assert!(
            !system.is_finished(),
            "serve monitor must stay alive after 1000 wakes"
        );
        shutdown.request_stop(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), system)
            .await
            .expect("serve system must stop")
            .expect("system join");
        assert!(result.is_ok(), "system failed: {result:?}");
    }
}
