// FORGE agent lifecycle — issue #333
//
// `AgentLifecycle` owns "is this agent live? if not, bring it up" logic. It
// exists so that `WakeService::dispatch_wake` (and future drivers #334/#335)
// can restore an agent's `memory persistent` and re-subscribe it to the bus
// BEFORE publishing a wake event — handlers must never observe empty state
// (Principle I, honesty).
//
// The module extracts the canonical "build an AgentProcess + wire bus +
// register + tokio::spawn" flow that `SystemRuntime::spawn_unsupervised`
// already implements, and exposes it as `rehydrate_or_spawn` for re-entry.
//
// Design notes:
// - `rehydrate_or_spawn` is idempotent on a per-alias basis: it first checks
//   `InstanceRegistry::find_by_name(decl_name)`; if any live instance exists,
//   it returns a handle without spawning a duplicate.
// - Memory restoration is reused verbatim from `AgentProcess::new` (the redb
//   key `agent:{decl_name}:memory` + `AgentMemory::restore_from_json`). To
//   surface `memory_keys_restored` for the tracer, we peek at the stored JSON
//   before constructing the process.
// - The wake path does NOT publish the event here; that's WakeService's job
//   once the handle is returned. Keeps single-responsibility.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch, OwnedRwLockReadGuard};
use uuid::Uuid;

use crate::runtime::agent::{declaration_has_shared_state, AgentProcess, LiveStateClaim};
use crate::runtime::event_bus::{EventBus, SharedEventBus};
use crate::runtime::executor::RuntimeError;
use crate::runtime::instance_registry::{
    detached_terminal, InstanceInfo, InstanceRegistry, ProcessState, SharedInstanceRegistry,
};
use crate::runtime::storage::SharedStorage;
use crate::runtime::task_owner::{InstanceCleanupGuard, RunOwner};
use crate::runtime::warded::{AgentBlueprint, WakeError, WakeReply, WakeRequest};

/// Result of a `rehydrate_or_spawn` call.
#[derive(Debug, Clone)]
pub struct AgentHandle {
    /// The blueprint key used to look up the agent (system alias).
    pub alias: String,
    /// The agent declaration name (used for redb storage keys and InstanceRegistry).
    pub agent_name: String,
    /// InstanceRegistry UUID of the live instance.
    pub instance_id: Uuid,
    /// `memory persistent` keys that were overwritten from redb during this
    /// call. Empty if the agent was already live (no new restore performed)
    /// or if no persisted memory exists yet.
    pub memory_keys_restored: Vec<String>,
    /// True if we reused an existing live instance rather than spawning one.
    pub was_already_live: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentLifecycleError {
    #[error("no blueprint declared for alias '{0}'")]
    NotDeclared(String),
    #[error("max_agents limit ({0}) reached")]
    MaxAgents(usize),
    #[error("spawn failed: {0}")]
    Spawn(String),
    #[error("agent system has terminated; wake for '{0}' rejected")]
    Terminated(String),
    #[error("agent '{0}' was escalated to a person and cannot be woken")]
    Escalated(String),
    #[error("agent '{0}' is restarting and cannot be woken yet")]
    Restarting(String),
    #[error("agent '{0}' is supervised by a warden whose run has stopped")]
    RunStopped(String),
    #[error("{0}")]
    Storage(RuntimeError),
    #[error("agent '{0}' did not stop within the wake bound")]
    EndingTimeout(String),
    #[error("agent '{0}' did not get an answer from its warden within the wake bound")]
    WardenTimeout(String),
}

/// How long a wake waits for an ending instance to leave the registry before
/// failing instead of reporting a delivery that never happened (#768).
pub const WAKE_ENDING_WAIT: Duration = Duration::from_secs(5);

/// How often a waiter re-checks an ending instance: going to `Ended` changes
/// no registry membership, so the watch channel alone would never wake it
/// (#768).
const WAKE_ENDING_POLL: Duration = Duration::from_millis(50);

enum InstanceScan {
    Live(InstanceInfo),
    Ending,
    Stale(Vec<Uuid>),
    Absent,
}

enum LiveLookup {
    Live(AgentHandle, OwnedRwLockReadGuard<EventBus>),
    Ending(watch::Receiver<u64>),
    Stale(Vec<Uuid>),
    Absent,
}

/// Classify the instances registered under `agent_name` while the caller holds
/// the registry and bus guards: `Stopping` and closed subscriptions are not
/// live; an instance with no subscriptions at all is live (#768).
fn scan_instances(registry: &InstanceRegistry, bus: &EventBus, agent_name: &str) -> InstanceScan {
    let mut stale = Vec::new();
    let mut ending = false;
    for info in registry.find_by_name(agent_name) {
        match info.process_state() {
            ProcessState::Ended => stale.push(info.instance_id),
            ProcessState::Stopping => ending = true,
            ProcessState::Running => {
                if bus.instance_accepts_events(info.instance_id) {
                    return InstanceScan::Live(info);
                }
                stale.push(info.instance_id);
            }
        }
    }
    if !stale.is_empty() {
        InstanceScan::Stale(stale)
    } else if ending {
        InstanceScan::Ending
    } else {
        InstanceScan::Absent
    }
}

/// Reusable spawner for in-process FORGE agents. Cloneable (shares state via `Arc`).
#[derive(Clone)]
pub struct AgentLifecycle {
    blueprints: Arc<HashMap<String, AgentBlueprint>>,
    instance_registry: SharedInstanceRegistry,
    event_bus: SharedEventBus,
    storage: Option<SharedStorage>,
    max_agents: Option<usize>,
    /// Event inbox capacity handed to every rehydrated agent (#607).
    inbox_capacity: usize,
    /// Set once the owning system has stopped; a later wake must not spawn.
    terminated: Arc<AtomicBool>,
    /// The owning run's owner, when this lifecycle belongs to a run (#641).
    /// A stopped owner also terminates the lifecycle.
    run_owner: Option<RunOwner>,
    /// Wake request channels of the wardens supervising declarations (#737).
    /// A supervised agent with no live instance is started through its warden.
    warden_wakes: HashMap<String, mpsc::Sender<WakeRequest>>,
    /// The owning run's shared cost tracker (#602): a wake-created agent's LLM
    /// calls count against the same budget as the rest of the run.
    cost_tracker: Option<crate::llm::cost_tracker::CostTracker>,
    /// Serialises wake admission from the live check through registration
    /// (#615, #650): it is held across process construction and the registry/bus
    /// lock loop, so a second wake waits and then returns the live handle.
    /// No path holds an awaited registry or bus guard while taking this mutex,
    /// and nothing called under it re-enters this lifecycle.
    admission: Arc<tokio::sync::Mutex<()>>,
}

impl AgentLifecycle {
    pub fn new(
        blueprints: Arc<HashMap<String, AgentBlueprint>>,
        instance_registry: SharedInstanceRegistry,
        event_bus: SharedEventBus,
        storage: Option<SharedStorage>,
        max_agents: Option<usize>,
    ) -> Self {
        Self {
            blueprints,
            instance_registry,
            event_bus,
            storage,
            max_agents,
            inbox_capacity: crate::runtime::event_bus::DEFAULT_CHANNEL_CAPACITY,
            terminated: Arc::new(AtomicBool::new(false)),
            run_owner: None,
            warden_wakes: HashMap::new(),
            cost_tracker: None,
            admission: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Attach the owning run's owner (#641). A stopped owner terminates the
    /// lifecycle and wake-created agents are admitted and tracked by it.
    pub fn with_run_owner(mut self, owner: RunOwner) -> Self {
        self.run_owner = Some(owner);
        self
    }

    /// Give the lifecycle the wake request channel of each warden, keyed by
    /// the declaration name it supervises (#737).
    pub fn with_warden_wakes(
        mut self,
        warden_wakes: HashMap<String, mpsc::Sender<WakeRequest>>,
    ) -> Self {
        self.warden_wakes = warden_wakes;
        self
    }

    pub fn with_inbox_capacity(mut self, capacity: usize) -> Self {
        self.inbox_capacity = capacity;
        self
    }

    /// Share the owning run's cost tracker with wake-created agents (#602).
    pub fn with_cost_tracker(mut self, tracker: crate::llm::cost_tracker::CostTracker) -> Self {
        self.cost_tracker = Some(tracker);
        self
    }

    /// Mark the owning system as terminated so later wakes are rejected.
    pub fn terminate(&self) {
        self.terminated.store(true, Ordering::SeqCst);
    }

    /// True once the owning system has terminated.
    pub fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::SeqCst)
            || self.run_owner.as_ref().is_some_and(RunOwner::is_stopped)
    }

    /// If a live instance of the agent bound to `alias` exists in the
    /// InstanceRegistry, return a handle referencing it. Otherwise, spawn a
    /// fresh `AgentProcess` (which restores `memory persistent` from redb and
    /// subscribes to the bus), register it, and launch its run loop.
    ///
    /// When this method returns `Ok`, the bus subscription is already live —
    /// so a subsequent `bus.publish(event)` is guaranteed to reach the agent
    /// (ordering is required by Principle I for `mode: wake` handlers).
    pub async fn rehydrate_or_spawn(
        &self,
        alias: &str,
    ) -> Result<AgentHandle, AgentLifecycleError> {
        let (handle, bus_guard) = self.rehydrate_or_spawn_for_publish(alias).await?;
        drop(bus_guard);
        Ok(handle)
    }

    /// Rehydrate or spawn the agent and return the bus read guard under which
    /// the caller publishes its wake (#768). The returned instance is known to
    /// accept events; an ending instance is waited for (bounded by
    /// [`WAKE_ENDING_WAIT`]) until it leaves the registry, then replaced.
    pub async fn rehydrate_or_spawn_for_publish(
        &self,
        alias: &str,
    ) -> Result<(AgentHandle, OwnedRwLockReadGuard<EventBus>), AgentLifecycleError> {
        if self.is_terminated() {
            return Err(AgentLifecycleError::Terminated(alias.to_string()));
        }

        // Blueprints are keyed by system-binding alias (e.g. "specialist"), but
        // correlation rows are written keyed by the agent declaration name
        // (e.g. "slack_specialist"). Fall back to a decl-name scan so either
        // identifier routes correctly.
        let blueprint = match self.blueprints.get(alias) {
            Some(bp) => bp,
            None => self
                .blueprints
                .values()
                .find(|bp| bp.decl.name.node == alias)
                .ok_or_else(|| AgentLifecycleError::NotDeclared(alias.to_string()))?,
        };
        let agent_name = blueprint.decl.name.node.clone();
        // The bound covers the wait for an ending instance to leave the
        // registry; no admission lock is held while waiting (#768).
        let deadline = tokio::time::Instant::now() + WAKE_ENDING_WAIT;

        loop {
            if let Some(result) = self
                .rehydrate_or_spawn_attempt(alias, blueprint, &agent_name, deadline)
                .await?
            {
                return Ok(result);
            }
        }
    }

    async fn rehydrate_or_spawn_attempt(
        &self,
        alias: &str,
        blueprint: &AgentBlueprint,
        agent_name: &str,
        deadline: tokio::time::Instant,
    ) -> Result<Option<(AgentHandle, OwnedRwLockReadGuard<EventBus>)>, AgentLifecycleError> {
        // Admission covers the live check through registration (#615): process
        // construction must not read stored state before a concurrent live
        // instance writes and ends. A second wake waits here and then reuses
        // the registered instance without building a process.
        let admission = self.admission.lock().await;
        match self.inspect_live(alias, agent_name).await {
            LiveLookup::Live(handle, bus_guard) => {
                drop(admission);
                return Ok(Some((handle, bus_guard)));
            }
            LiveLookup::Ending(mut changes) => {
                drop(admission);
                self.wait_for_ending(alias, &mut changes, deadline).await?;
                return Ok(None);
            }
            LiveLookup::Stale(ids) => {
                let mut registry = self.instance_registry.write().await;
                for id in ids {
                    registry.unregister(&id);
                }
                drop(registry);
                drop(admission);
                return Ok(None);
            }
            LiveLookup::Absent => {}
        }

        if let Some(sender) = self.warden_wakes.get(agent_name).cloned() {
            drop(admission);
            return self.ask_warden(alias, agent_name, sender, deadline).await;
        }

        // Enforce max_agents (mirrors SystemRuntime::spawn_unsupervised).
        if let Some(max) = self.max_agents {
            let current = self.instance_registry.read().await.active_count();
            if current >= max {
                return Err(AgentLifecycleError::MaxAgents(max));
            }
        }

        // Take the live-state claim before reading stored state and building
        // the process (#615), as SystemRuntime::spawn_unsupervised does. If the
        // claim is held, another path may have registered the declaration
        // between the live check above and the claim attempt.
        let live_claim = match self.storage.as_ref() {
            Some(storage) => {
                let has_shared_state = declaration_has_shared_state(storage, &blueprint.decl)
                    .map_err(AgentLifecycleError::Storage)?;
                if has_shared_state {
                    match LiveStateClaim::acquire(storage.clone(), agent_name) {
                        Some(claim) => Some(claim),
                        None => {
                            if matches!(
                                self.inspect_live(alias, agent_name).await,
                                LiveLookup::Absent
                            ) {
                                return Err(AgentLifecycleError::Storage(
                                    RuntimeError::DuplicateAgentState {
                                        agent: agent_name.to_string(),
                                    },
                                ));
                            }
                            drop(admission);
                            return Ok(None);
                        }
                    }
                } else {
                    None
                }
            }
            None => None,
        };

        // Build AgentProcess (restores memory + state machine internally).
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
        if let Some(ref tracker) = self.cost_tracker {
            process = process.with_cost_tracker_opt(Some(tracker.clone()));
        }
        if let Some(ref se) = blueprint.skill_executor {
            process = process.with_skill_executor(se.clone());
        }
        if let Some(err) = process.take_startup_error() {
            return Err(AgentLifecycleError::Storage(err));
        }
        let memory_keys_restored = process.restored_memory_keys().to_vec();

        let instance_id = process.identity().instance_id;
        let process_state = process.process_state();
        process = process.with_identity_token();
        if let Some(owner) = self.run_owner.clone() {
            process = process.with_run_owner(owner);
        }
        let context_ref = process.context().clone();
        let task_registry = self.instance_registry.clone();
        let lifecycle = self.clone();

        // Admission (#641 decisions 5 and 6): identity before subscription and
        // no suspension point after the guards are taken.
        // (a) Never await one lock while holding the other, so a normal
        // completion can still take the registry to close detached tracking.
        // (b) Keep the lock that was waited for and try the other without
        // blocking, so concurrent admissions cannot livelock re-trying.
        // The admission mutex serialises this loop (#650).
        let (mut registry, mut bus_guard) = loop {
            let registry = self.instance_registry.clone().write_owned().await;
            if let Ok(bus_guard) = self.event_bus.clone().try_write_owned() {
                break (registry, bus_guard);
            }
            drop(registry);
            let bus_guard = self.event_bus.clone().write_owned().await;
            if let Ok(registry) = self.instance_registry.clone().try_write_owned() {
                break (registry, bus_guard);
            }
            drop(bus_guard);
        };
        if self.is_terminated() {
            return Err(AgentLifecycleError::Terminated(alias.to_string()));
        }
        // Another path (a warded spawn or a stateless declaration without a
        // claim) can still register between the claim and this guard; reuse
        // a live instance, or let the next loop iteration wait for an ending
        // one or drop stale entries.
        match scan_instances(&registry, &bus_guard, agent_name) {
            InstanceScan::Absent => {}
            InstanceScan::Live(_) | InstanceScan::Ending | InstanceScan::Stale(_) => {
                drop(bus_guard);
                drop(registry);
                drop(admission);
                return Ok(None);
            }
        }

        process = process.subscribe_with_guard(&self.event_bus, &mut bus_guard);
        registry.register_with_id_with_context_and_state(
            instance_id,
            agent_name,
            Some(alias),
            context_ref,
            process_state,
        );
        drop(admission);

        if let Some(owner) = self.run_owner.clone() {
            if !owner.own_instance(instance_id) {
                registry.unregister(&instance_id);
                bus_guard.unsubscribe_instance(&instance_id);
                return Err(AgentLifecycleError::Terminated(alias.to_string()));
            }
            process.arm_for_run();
            let cleanup = InstanceCleanupGuard::new(
                Some(task_registry),
                Some(self.event_bus.clone()),
                Some(owner.clone()),
                instance_id,
            );
            let handle = match owner.try_spawn(async move {
                let cleanup = cleanup;
                let result = process.run().await;
                drop(process);
                if let Err(ref err) = result {
                    if detached_terminal(err) {
                        lifecycle.terminate();
                    }
                }
                cleanup.finish().await;
                result
            }) {
                Some(handle) => handle,
                None => {
                    registry.unregister(&instance_id);
                    bus_guard.unsubscribe_instance(&instance_id);
                    owner.forget_instance(&instance_id);
                    return Err(AgentLifecycleError::Terminated(alias.to_string()));
                }
            };
            registry.track_detached(handle);
            let bus_guard = bus_guard.downgrade();
            drop(registry);
            return Ok(Some((
                AgentHandle {
                    alias: alias.to_string(),
                    agent_name: agent_name.to_string(),
                    instance_id,
                    memory_keys_restored,
                    was_already_live: false,
                },
                bus_guard,
            )));
        }

        // Spawn-to-registry handoff (#624 decisions 5, 6, 7, 8): hold the
        // registry write guard across the terminated check, spawn and
        // track_detached, so no suspension point can drop the handle.
        let cleanup = InstanceCleanupGuard::new(
            Some(task_registry),
            Some(self.event_bus.clone()),
            None,
            instance_id,
        );
        let handle = tokio::spawn(async move {
            let cleanup = cleanup;
            let result = process.run().await;
            drop(process);
            if let Err(ref err) = result {
                if detached_terminal(err) {
                    lifecycle.terminate();
                }
            }
            cleanup.finish().await;
            result
        });
        registry.track_detached(handle);
        let bus_guard = bus_guard.downgrade();
        drop(registry);
        Ok(Some((
            AgentHandle {
                alias: alias.to_string(),
                agent_name: agent_name.to_string(),
                instance_id,
                memory_keys_restored,
                was_already_live: false,
            },
            bus_guard,
        )))
    }

    async fn acquire_read_pair(
        &self,
    ) -> (
        OwnedRwLockReadGuard<InstanceRegistry>,
        OwnedRwLockReadGuard<EventBus>,
    ) {
        loop {
            let registry = self.instance_registry.clone().read_owned().await;
            if let Ok(bus_guard) = self.event_bus.clone().try_read_owned() {
                return (registry, bus_guard);
            }
            drop(registry);
            let bus_guard = self.event_bus.clone().read_owned().await;
            if let Ok(registry) = self.instance_registry.clone().try_read_owned() {
                return (registry, bus_guard);
            }
            drop(bus_guard);
        }
    }

    async fn inspect_live(&self, alias: &str, agent_name: &str) -> LiveLookup {
        let (registry, bus_guard) = self.acquire_read_pair().await;
        let changes = registry.subscribe_changes();
        match scan_instances(&registry, &bus_guard, agent_name) {
            InstanceScan::Live(info) => LiveLookup::Live(
                AgentHandle {
                    alias: alias.to_string(),
                    agent_name: agent_name.to_string(),
                    instance_id: info.instance_id,
                    memory_keys_restored: Vec::new(),
                    was_already_live: true,
                },
                bus_guard,
            ),
            InstanceScan::Ending => {
                drop(bus_guard);
                LiveLookup::Ending(changes)
            }
            InstanceScan::Stale(ids) => {
                drop(bus_guard);
                LiveLookup::Stale(ids)
            }
            InstanceScan::Absent => {
                drop(bus_guard);
                LiveLookup::Absent
            }
        }
    }

    async fn wait_for_ending(
        &self,
        alias: &str,
        changes: &mut watch::Receiver<u64>,
        deadline: tokio::time::Instant,
    ) -> Result<(), AgentLifecycleError> {
        let now = tokio::time::Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(WAKE_ENDING_POLL);
        if matches!(
            tokio::time::timeout(wait, changes.changed()).await,
            Ok(Err(_))
        ) {
            // A closed watch returns at once; wait out the poll interval
            // instead of spinning until the deadline.
            tokio::time::sleep(wait).await;
        }
        if tokio::time::Instant::now() >= deadline {
            Err(AgentLifecycleError::EndingTimeout(alias.to_string()))
        } else {
            Ok(())
        }
    }

    /// Ask the warden supervising `agent_name` to start the agent and wait,
    /// still under the admission lock, until it is subscribed (#737). A closed
    /// channel (warden ended or ending) refuses at once; the whole wake stays
    /// bounded by `deadline`.
    async fn ask_warden(
        &self,
        alias: &str,
        agent_name: &str,
        sender: mpsc::Sender<WakeRequest>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<(AgentHandle, OwnedRwLockReadGuard<EventBus>)>, AgentLifecycleError> {
        let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (reply, answer) = tokio::sync::oneshot::channel();
        let request = WakeRequest {
            agent_name: agent_name.to_string(),
            reply,
        };
        match tokio::time::timeout(wait, sender.send(request)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(AgentLifecycleError::RunStopped(agent_name.to_string()));
            }
            Err(_) => {
                return Err(AgentLifecycleError::WardenTimeout(alias.to_string()));
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, answer).await {
            Ok(Ok(Ok(WakeReply::Started(mut handle, guard)))) => {
                handle.alias = alias.to_string();
                Ok(Some((handle, guard)))
            }
            Ok(Ok(Ok(WakeReply::AlreadyLive))) => Ok(None),
            Ok(Ok(Err(err))) => Err(Self::warden_refusal(agent_name, err)),
            Ok(Err(_)) => Err(AgentLifecycleError::RunStopped(agent_name.to_string())),
            Err(_) => Err(AgentLifecycleError::WardenTimeout(alias.to_string())),
        }
    }

    fn warden_refusal(agent_name: &str, err: WakeError) -> AgentLifecycleError {
        match err {
            WakeError::Escalated => AgentLifecycleError::Escalated(agent_name.to_string()),
            WakeError::Restarting => AgentLifecycleError::Restarting(agent_name.to_string()),
            WakeError::MaxAgents(max) => AgentLifecycleError::MaxAgents(max),
            WakeError::Stopped => AgentLifecycleError::RunStopped(agent_name.to_string()),
            WakeError::Storage(err) => AgentLifecycleError::Storage(err),
            WakeError::Spawn(message) => AgentLifecycleError::Spawn(message),
        }
    }

    /// Intersect the JSON keys stored at `agent:{name}:memory` with the
    /// declared `memory` field names. Returns keys that will be overwritten
    /// during `AgentMemory::restore_from_json`.
    #[cfg(test)]
    fn peek_restored_keys(
        &self,
        agent_name: &str,
        declared: &[crate::ast::Spanned<crate::ast::FieldDef>],
    ) -> Vec<String> {
        let Some(store) = self.storage.as_ref() else {
            return Vec::new();
        };
        let key = format!("agent:{}:memory", agent_name);
        let Ok(Some(json)) = store.get(&key) else {
            return Vec::new();
        };
        crate::runtime::agent::restored_memory_keys(&json, declared)
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{AgentDecl, Program, Span, Spanned};
    use crate::llm::registry::ProviderRegistry;
    use crate::runtime::event_bus::EventBus;
    use crate::runtime::instance_registry::InstanceRegistry;
    use crate::runtime::storage::ForgeStorage;

    fn sp<T>(node: T) -> Spanned<T> {
        Spanned {
            node,
            span: Span { start: 0, end: 0 },
        }
    }

    fn empty_program() -> Program {
        Program {
            boundary: None,
            items: Vec::new(),
        }
    }

    fn minimal_decl(name: &str) -> AgentDecl {
        AgentDecl {
            exportable: false,
            name: sp(name.to_string()),
            lifecycle: None,
            memory: Vec::new(),
            memory_persistent: false,
            knowledge: None,
            allows: Vec::new(),
            timers: Vec::new(),
            schedules: Vec::new(),
            correlates: Vec::new(),
            webhooks: vec![],
            subscriptions: Vec::new(),
            warden_override: Vec::new(),
            handlers: Vec::new(),
            stuck_policy: None,
        }
    }

    fn blueprint_for(decl: AgentDecl) -> AgentBlueprint {
        AgentBlueprint {
            decl,
            states: None,
            program: empty_program(),
            registry: Arc::new(ProviderRegistry::new("test")),
            tracer: None,
            skill_executor: None,
            source: None,
        }
    }

    fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
        let dir = tempfile::tempdir().unwrap();
        let s = ForgeStorage::open(&dir.path().join("t.redb")).unwrap();
        (dir, Arc::new(s))
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_fails_when_alias_undeclared() {
        let blueprints = Arc::new(HashMap::new());
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let lifecycle = AgentLifecycle::new(blueprints, reg, bus, None, None);

        let err = lifecycle.rehydrate_or_spawn("missing").await.unwrap_err();
        assert!(matches!(err, AgentLifecycleError::NotDeclared(ref a) if a == "missing"));
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_reuses_existing_live_instance() {
        let decl = minimal_decl("probe");
        let mut bps = HashMap::new();
        bps.insert("probe".to_string(), blueprint_for(decl.clone()));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let lifecycle = AgentLifecycle::new(blueprints, reg.clone(), bus, None, None);

        let first = lifecycle.rehydrate_or_spawn("probe").await.unwrap();
        assert!(!first.was_already_live);
        let second = lifecycle.rehydrate_or_spawn("probe").await.unwrap();
        assert!(second.was_already_live);
        assert_eq!(first.instance_id, second.instance_id);
        // Only one instance in the registry.
        assert_eq!(reg.read().await.find_by_name("probe").len(), 1);
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_asks_warden_by_alias_and_declaration_name() {
        let decl = minimal_decl("slack_specialist");
        let mut bps = HashMap::new();
        bps.insert("specialist".to_string(), blueprint_for(decl));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let (tx, mut rx) = mpsc::channel::<WakeRequest>(4);
        let mut wakes = HashMap::new();
        wakes.insert("slack_specialist".to_string(), tx);
        let warden = tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                assert_eq!(request.agent_name, "slack_specialist");
                let _ = request.reply.send(Err(WakeError::Escalated));
            }
        });
        let lifecycle =
            AgentLifecycle::new(blueprints, reg, bus, None, None).with_warden_wakes(wakes);

        for name in ["specialist", "slack_specialist"] {
            let err = lifecycle.rehydrate_or_spawn(name).await.unwrap_err();
            assert!(
                matches!(err, AgentLifecycleError::Escalated(ref n) if n == "slack_specialist"),
                "unexpected error for {name}: {err:?}"
            );
            assert_eq!(
                err.to_string(),
                "agent 'slack_specialist' was escalated to a person and cannot be woken"
            );
        }
        drop(lifecycle);
        warden.await.expect("warden task");
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_refuses_at_once_when_warden_channel_is_closed() {
        let decl = minimal_decl("slack_specialist");
        let mut bps = HashMap::new();
        bps.insert("specialist".to_string(), blueprint_for(decl));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let mut wakes = HashMap::new();
        wakes.insert("slack_specialist".to_string(), tx);
        let lifecycle =
            AgentLifecycle::new(blueprints, reg, bus, None, None).with_warden_wakes(wakes);

        let err = lifecycle
            .rehydrate_or_spawn("specialist")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AgentLifecycleError::RunStopped(ref n) if n == "slack_specialist"),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "agent 'slack_specialist' is supervised by a warden whose run has stopped"
        );
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_reuses_live_supervised_instance() {
        let decl = minimal_decl("probe");
        let mut bps = HashMap::new();
        bps.insert("probe".to_string(), blueprint_for(decl));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let spawner = AgentLifecycle::new(blueprints.clone(), reg.clone(), bus.clone(), None, None);
        let first = spawner.rehydrate_or_spawn("probe").await.unwrap();

        let (tx, _rx) = mpsc::channel(1);
        let mut wakes = HashMap::new();
        wakes.insert("probe".to_string(), tx);
        let lifecycle =
            AgentLifecycle::new(blueprints, reg, bus, None, None).with_warden_wakes(wakes);
        let second = lifecycle.rehydrate_or_spawn("probe").await.unwrap();
        assert!(second.was_already_live);
        assert_eq!(first.instance_id, second.instance_id);
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_recreates_unsupervised_instance() {
        let decl = minimal_decl("probe");
        let mut bps = HashMap::new();
        bps.insert("probe".to_string(), blueprint_for(decl));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let (tx, _rx) = mpsc::channel(1);
        let mut wakes = HashMap::new();
        wakes.insert("someone_else".to_string(), tx);
        let lifecycle =
            AgentLifecycle::new(blueprints, reg.clone(), bus, None, None).with_warden_wakes(wakes);

        let first = lifecycle.rehydrate_or_spawn("probe").await.unwrap();
        reg.write().await.unregister(&first.instance_id);
        let second = lifecycle.rehydrate_or_spawn("probe").await.unwrap();
        assert!(!second.was_already_live);
        assert_ne!(first.instance_id, second.instance_id);
    }

    #[tokio::test]
    async fn rehydrate_or_spawn_enforces_max_agents() {
        let decl = minimal_decl("probe");
        let mut bps = HashMap::new();
        bps.insert("probe".to_string(), blueprint_for(decl));
        let blueprints = Arc::new(bps);
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        // Pre-populate registry so max_agents=1 is already reached.
        reg.write().await.register("other", None);

        let lifecycle = AgentLifecycle::new(blueprints, reg, bus, None, Some(1));
        let err = lifecycle.rehydrate_or_spawn("probe").await.unwrap_err();
        assert!(matches!(err, AgentLifecycleError::MaxAgents(1)));
    }

    #[tokio::test]
    async fn rehydrated_agent_subscribes_to_wake_schedule_emit_event() {
        use crate::ast::{ScheduleField, ScheduleMode, WhenExpr};
        // Regression: for `mode: wake` schedules, the rehydrated agent must
        // subscribe to the `emit:` event name (or `{name}.tick` fallback),
        // not the schedule name itself, because that's what WakeService
        // publishes. Live serve caught `subscribers: 0` on DriftCheckDue
        // before this was fixed in `with_event_bus` (#333).
        let schedule = ScheduleField {
            name: sp("drift_check".to_string()),
            when: Some(sp(WhenExpr::Every(crate::ast::Duration {
                value: 30,
                unit: crate::ast::DurationUnit::Seconds,
            }))),
            mode: Some(sp(ScheduleMode::Wake)),
            prompt: None,
            emit: Some(sp("DriftCheckDue".to_string())),
            precision: None,
            duplicates: Vec::new(),
        };
        let mut decl = minimal_decl("drift_watcher");
        decl.schedules = vec![sp(schedule)];

        let mut bps = HashMap::new();
        bps.insert("drift_watcher".to_string(), blueprint_for(decl));
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let lifecycle = AgentLifecycle::new(Arc::new(bps), reg, bus.clone(), None, None);

        let _ = lifecycle.rehydrate_or_spawn("drift_watcher").await.unwrap();

        let bus_guard = bus.read().await;
        assert_eq!(
            bus_guard.subscriber_count("DriftCheckDue"),
            1,
            "agent must subscribe to the schedule's emit event, not its name"
        );
        assert_eq!(
            bus_guard.subscriber_count("drift_check"),
            0,
            "agent must NOT subscribe to the schedule name under mode: wake"
        );
    }

    #[tokio::test]
    async fn rehydrated_agent_subscribes_to_tick_fallback_without_emit() {
        use crate::ast::{ScheduleField, ScheduleMode, WhenExpr};
        let schedule = ScheduleField {
            name: sp("heartbeat".to_string()),
            when: Some(sp(WhenExpr::Every(crate::ast::Duration {
                value: 30,
                unit: crate::ast::DurationUnit::Seconds,
            }))),
            mode: Some(sp(ScheduleMode::Wake)),
            prompt: None,
            emit: None,
            precision: None,
            duplicates: Vec::new(),
        };
        let mut decl = minimal_decl("beat_watcher");
        decl.schedules = vec![sp(schedule)];

        let mut bps = HashMap::new();
        bps.insert("beat_watcher".to_string(), blueprint_for(decl));
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let lifecycle = AgentLifecycle::new(Arc::new(bps), reg, bus.clone(), None, None);

        let _ = lifecycle.rehydrate_or_spawn("beat_watcher").await.unwrap();

        let bus_guard = bus.read().await;
        assert_eq!(bus_guard.subscriber_count("heartbeat.tick"), 1);
    }

    #[tokio::test]
    async fn a_late_warden_does_not_block_a_wake_of_another_warden() {
        let mut bps = HashMap::new();
        bps.insert("slow".to_string(), blueprint_for(minimal_decl("slow")));
        bps.insert("fast".to_string(), blueprint_for(minimal_decl("fast")));
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));

        let (slow_tx, mut slow_rx) = mpsc::channel::<WakeRequest>(1);
        let (slow_seen_tx, slow_seen_rx) = tokio::sync::oneshot::channel();
        let (release_slow_tx, release_slow_rx) = tokio::sync::oneshot::channel();
        let slow_warden = tokio::spawn(async move {
            let request = slow_rx.recv().await.expect("slow wake request");
            let _ = slow_seen_tx.send(());
            let _ = release_slow_rx.await;
            let _ = request.reply.send(Err(WakeError::Escalated));
        });

        let (fast_tx, mut fast_rx) = mpsc::channel::<WakeRequest>(1);
        let fast_bus = bus.clone();
        let fast_warden = tokio::spawn(async move {
            let request = fast_rx.recv().await.expect("fast wake request");
            let guard = fast_bus.read_owned().await;
            let handle = AgentHandle {
                alias: "fast".to_string(),
                agent_name: "fast".to_string(),
                instance_id: Uuid::new_v4(),
                memory_keys_restored: vec!["note".to_string()],
                was_already_live: false,
            };
            let _ = request.reply.send(Ok(WakeReply::Started(handle, guard)));
        });

        let mut wakes = HashMap::new();
        wakes.insert("slow".to_string(), slow_tx);
        wakes.insert("fast".to_string(), fast_tx);
        let lifecycle =
            AgentLifecycle::new(Arc::new(bps), reg, bus, None, None).with_warden_wakes(wakes);

        let slow_lifecycle = lifecycle.clone();
        let slow_wake =
            tokio::spawn(async move { slow_lifecycle.rehydrate_or_spawn("slow").await });
        slow_seen_rx
            .await
            .expect("slow warden received its request");

        let fast_wake =
            tokio::time::timeout(Duration::from_secs(2), lifecycle.rehydrate_or_spawn("fast"))
                .await
                .expect("a slow warden must not hold up another agent's wake")
                .expect("the fast wake succeeds");
        assert_eq!(fast_wake.alias, "fast");
        assert_eq!(fast_wake.memory_keys_restored, vec!["note".to_string()]);
        assert!(!fast_wake.was_already_live);

        release_slow_tx.send(()).expect("release the slow warden");
        let slow_err = slow_wake.await.expect("slow wake join").unwrap_err();
        assert!(matches!(slow_err, AgentLifecycleError::Escalated(_)));
        slow_warden.await.expect("slow warden task");
        fast_warden.await.expect("fast warden task");
    }

    #[tokio::test(start_paused = true)]
    async fn warden_timeout_has_its_own_text() {
        let mut bps = HashMap::new();
        bps.insert("probe".to_string(), blueprint_for(minimal_decl("probe")));
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let (tx, _rx) = mpsc::channel::<WakeRequest>(1);
        let mut wakes = HashMap::new();
        wakes.insert("probe".to_string(), tx);
        let lifecycle =
            AgentLifecycle::new(Arc::new(bps), reg, bus, None, None).with_warden_wakes(wakes);

        let err = lifecycle
            .rehydrate_or_spawn("probe")
            .await
            .expect_err("an unanswered warden wake must time out");
        assert!(
            matches!(err, AgentLifecycleError::WardenTimeout(ref name) if name == "probe"),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "agent 'probe' did not get an answer from its warden within the wake bound"
        );
        assert_ne!(
            err.to_string(),
            AgentLifecycleError::EndingTimeout("probe".to_string()).to_string()
        );
    }

    #[tokio::test]
    async fn a_wake_start_that_retires_on_start_creates_one_instance() {
        let program = crate::parser::parse(
            r#"agent worker
  on start
    retire

warden boss
  manages [worker]
  on crash: restart, self
"#,
        )
        .expect("parse source");
        let warden_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                crate::ast::TopLevel::Warden(warden) => Some(warden.clone()),
                _ => None,
            })
            .expect("warden declaration");
        let agent_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                crate::ast::TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
                _ => None,
            })
            .expect("agent declaration");
        let mut providers = ProviderRegistry::new("mock");
        providers.register(
            "mock",
            Arc::new(crate::llm::providers::mock::MockProvider::new("mock")),
        );
        let providers = Arc::new(providers);
        let tracer = crate::tracer::Tracer::with_capture();
        let bus: SharedEventBus = Arc::new(tokio::sync::RwLock::new(EventBus::new(Some(
            tracer.clone(),
        ))));
        let reg: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));

        let mut warded = crate::runtime::warded::WardedRuntime::with_shared_infrastructure(
            warden_decl,
            &program,
            providers.clone(),
            Some(tracer.clone()),
            bus.clone(),
            reg.clone(),
            None,
        );
        warded.set_serve_lifetime(true);
        let warden_tx = warded.wake_sender();
        let warden_signals = warded.signal_sender();
        let warden_run = tokio::spawn(async move { warded.run().await });

        let mut bps = HashMap::new();
        bps.insert(
            "worker".to_string(),
            AgentBlueprint {
                decl: agent_decl,
                states: None,
                program: program.clone(),
                registry: providers,
                tracer: Some(tracer.clone()),
                skill_executor: None,
                source: None,
            },
        );
        let (lc_tx, mut lc_rx) = mpsc::channel::<WakeRequest>(1);
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let proxy = tokio::spawn(async move {
            let request = lc_rx.recv().await.expect("lifecycle wake request");
            let (reply, answer) = tokio::sync::oneshot::channel();
            warden_tx
                .send(WakeRequest {
                    agent_name: request.agent_name,
                    reply,
                })
                .await
                .expect("forward wake to warden");
            let _ = seen_tx.send(());
            let answer = answer.await.expect("warden answer");
            let _ = request.reply.send(answer);
        });
        let mut wakes = HashMap::new();
        wakes.insert("worker".to_string(), lc_tx);
        let lifecycle =
            AgentLifecycle::new(Arc::new(bps), reg, bus, None, None).with_warden_wakes(wakes);

        let wake_lifecycle = lifecycle.clone();
        let wake_task =
            tokio::spawn(async move { wake_lifecycle.rehydrate_or_spawn("worker").await });
        seen_rx.await.expect("proxy saw the wake request");

        let admission = lifecycle.admission.clone();
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let lock_holder = tokio::spawn(async move {
            let _guard = admission.lock().await;
            let _ = locked_tx.send(());
            let _ = release_rx.await;
        });
        tokio::time::timeout(Duration::from_secs(5), locked_rx)
            .await
            .expect("admission lock handoff within the bound")
            .expect("admission lock acquired");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tracer.captured_log().iter().any(|(name, value)| {
                name == "AgentShutdown" && value["agent"] == "worker" && value["reason"] == "retire"
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the woken agent retires on start");
        release_tx.send(()).expect("release admission");
        lock_holder.await.expect("lock holder join");

        let handle = tokio::time::timeout(Duration::from_secs(5), wake_task)
            .await
            .expect("wake finishes")
            .expect("wake join")
            .expect("wake succeeds");
        assert!(!handle.was_already_live, "the warden started the instance");
        let starts = tracer
            .captured_log()
            .iter()
            .filter(|(name, value)| name == "AgentStarted" && value["agent"] == "worker")
            .count();
        assert_eq!(starts, 1, "one wake starts one instance");

        warden_signals
            .send(crate::runtime::agent::AgentSignal::Shutdown)
            .await
            .expect("stop the warden");
        warden_run
            .await
            .expect("warden join")
            .expect("warden result");
        proxy.await.expect("proxy join");
    }

    #[tokio::test]
    async fn peek_restored_keys_returns_intersection_with_declared_fields() {
        use crate::ast::{FieldDef, TypeName};
        let (_guard, storage) = temp_storage();
        // Write a JSON blob with two known fields and one unknown.
        let stored = serde_json::json!({
            "known_a": { "value": { "Text": "hello" }, "confidence": 1.0, "provenance": [] },
            "known_b": { "value": { "Number": 3.0 }, "confidence": 1.0, "provenance": [] },
            "not_declared": { "value": { "Text": "noise" }, "confidence": 1.0, "provenance": [] },
        });
        storage
            .store("agent:probe:memory", &stored.to_string())
            .unwrap();

        let declared = vec![
            sp(FieldDef {
                name: "known_a".to_string(),
                type_name: sp(TypeName::Text),
            }),
            sp(FieldDef {
                name: "known_b".to_string(),
                type_name: sp(TypeName::Number),
            }),
            sp(FieldDef {
                name: "undeclared_in_storage".to_string(),
                type_name: sp(TypeName::Text),
            }),
        ];

        let blueprints = Arc::new(HashMap::new());
        let reg = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = Arc::new(tokio::sync::RwLock::new(EventBus::new(None)));
        let lifecycle = AgentLifecycle::new(blueprints, reg, bus, Some(storage), None);

        let keys = lifecycle.peek_restored_keys("probe", &declared);
        assert_eq!(keys, vec!["known_a".to_string(), "known_b".to_string()]);
    }
}
