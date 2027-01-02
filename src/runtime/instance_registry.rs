// FORGE agent instance registry — issue #82
// Tracks all living agent instances at runtime for discovery and composition.
// Principle VI (Self-Reference): agents need to discover and compose with other agents.
// Extended for introspection (issue #139): stores AgentContext refs for deep inspection.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::watch;
use uuid::Uuid;

use crate::runtime::agent::AgentContext;
use crate::runtime::executor::{is_fatal_state_error, RuntimeError};
use crate::runtime::task_owner::RunOwner;

// Bound a long-running server while keeping recent ended children findable (#786).
#[cfg(not(test))]
const MAX_ENDED_INSTANCES: usize = 1000;
// Keep unit tests fast without adding a public knob for the cap.
#[cfg(test)]
const MAX_ENDED_INSTANCES: usize = 8;

/// A detached child's terminal error ends the run (#602 decision 18, #615):
/// budget, retry limit, inbox overflow, exit, and fatal state errors.
pub(crate) fn detached_terminal(err: &RuntimeError) -> bool {
    matches!(
        err,
        RuntimeError::BudgetExceeded { .. }
            | RuntimeError::RetryLimitExceeded { .. }
            | RuntimeError::InboxOverflow { .. }
            | RuntimeError::Exit(_)
    ) || is_fatal_state_error(err)
}

// ── Instance Status ─────────────────────────────────────────────────────────

/// Current status of an agent instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceStatus {
    Running,
    Stopping,
    Ended,
}

/// Lifecycle state of one agent process, shared with its registry entry
/// (#768). `Ended` is terminal and is set by `AgentProcess::drop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Stopping,
    Ended,
}

/// Shared cell for one process's [`ProcessState`] (#768).
#[derive(Debug, Clone)]
pub struct SharedProcessState {
    state: Arc<Mutex<ProcessState>>,
    /// Set once the result is decided and the process is finishing; a
    /// cancellation must not cut off that ending (#904).
    finalizing: Arc<AtomicBool>,
    /// Signals when the result stands and emitted events are delivered,
    /// before resource and worktree cleanup finishes (#904).
    settled: watch::Sender<bool>,
    /// `retire "<name>"` asks the target to finish gracefully (#904).
    retire: watch::Sender<bool>,
    /// Wakes a run that did not end at the stop limit so it can be cut off
    /// (#904).
    cancel: watch::Sender<bool>,
}

impl SharedProcessState {
    pub fn running() -> Self {
        let (settled, _) = watch::channel(false);
        let (retire, _) = watch::channel(false);
        let (cancel, _) = watch::channel(false);
        Self {
            state: Arc::new(Mutex::new(ProcessState::Running)),
            finalizing: Arc::new(AtomicBool::new(false)),
            settled,
            retire,
            cancel,
        }
    }

    pub fn get(&self) -> ProcessState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mark the process as stopping; an already-ended process stays ended.
    pub fn mark_stopping(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state == ProcessState::Running {
            *state = ProcessState::Stopping;
        }
    }

    /// Mark the process as ended.
    pub fn mark_ended(&self) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = ProcessState::Ended;
        self.mark_settled();
    }

    /// Disable cancellation once the process has begun finishing its result.
    pub(crate) fn begin_settling(&self) {
        self.finalizing.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_finalizing(&self) -> bool {
        self.finalizing.load(Ordering::SeqCst)
    }

    /// The result stands and emitted events were delivered.
    pub(crate) fn mark_settled(&self) {
        self.settled.send_replace(true);
    }

    /// Wait until the result stands and emitted events were delivered, not
    /// waiting for resource or worktree cleanup (#904).
    pub(crate) async fn wait_settled(&self) {
        if *self.settled.borrow() {
            return;
        }
        let mut rx = self.settled.subscribe();
        let _ = rx.wait_for(|settled| *settled).await;
    }

    /// Ask the process to end like a plain `retire` after its current handler
    /// (#904). Marking it stopping keeps a replacement or a wake from starting
    /// while it finishes.
    pub(crate) fn request_retire(&self) {
        self.mark_stopping();
        self.retire.send_replace(true);
    }

    /// Cut the process off when it did not end at the stop limit (#904).
    pub(crate) fn request_cancel(&self) {
        self.cancel.send_replace(true);
    }

    pub(crate) fn retire_receiver(&self) -> watch::Receiver<bool> {
        self.retire.subscribe()
    }

    pub(crate) fn cancel_receiver(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }
}

// ── Instance Info ───────────────────────────────────────────────────────────

/// Metadata about a single running agent instance.
#[derive(Debug, Clone)]
pub struct InstanceInfo {
    pub instance_id: Uuid,
    pub agent_name: String,
    pub alias: Option<String>,
    pub lifecycle_state: Option<String>,
    pub spawned_at: Instant,
    pub status: InstanceStatus,
    /// Shared with the process that owns this entry (#768).
    pub(crate) process_state: SharedProcessState,
    /// Optional handle to the agent's runtime context (for deep introspection).
    pub context: Option<Arc<Mutex<AgentContext>>>,
}

impl InstanceInfo {
    pub fn process_state(&self) -> ProcessState {
        self.process_state.get()
    }

    /// Wait until the process result stands and events are delivered.
    pub(crate) async fn wait_settled(&self) {
        self.process_state.wait_settled().await;
    }

    /// Lightweight JSON summary (no context lock required).
    pub fn to_json_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.instance_id.to_string(),
            "name": self.agent_name,
            "alias": self.alias,
            "lifecycle_state": self.lifecycle_state,
            "uptime_ms": self.spawned_at.elapsed().as_millis() as u64,
            "status": match self.status {
                InstanceStatus::Running => "running",
                InstanceStatus::Stopping => "stopping",
                InstanceStatus::Ended => "ended",
            },
        })
    }

    /// Deep JSON snapshot — locks AgentContext to read memory, timers, stuck state.
    pub fn to_json_deep(&self) -> serde_json::Value {
        let mut obj = self.to_json_summary();
        if let Some(ref ctx_lock) = self.context {
            if let Ok(ctx) = ctx_lock.try_lock() {
                // Memory fields
                let memory = ctx
                    .memory
                    .to_json()
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .unwrap_or(serde_json::Value::Null);
                obj["memory"] = memory;

                // Timer states
                let timer_map: serde_json::Map<String, serde_json::Value> = ctx
                    .timer_manager
                    .all_states()
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(format!("{:?}", v))))
                    .collect();
                obj["timers"] = serde_json::Value::Object(timer_map);

                // Stuck / hallucination flags
                obj["stuck"] = serde_json::Value::Bool(ctx.stuck_detector.is_stuck());
                obj["hallucinating"] =
                    serde_json::Value::Bool(ctx.stuck_detector.is_hallucinating());

                // Event sink counts
                obj["event_count"] = serde_json::json!(ctx.event_sink.emitted.len());
                obj["escalation_count"] = serde_json::json!(ctx.event_sink.escalations.len());

                // Knowledge store
                if let Some(ref ks_arc) = ctx.knowledge_store {
                    let ks = ks_arc.lock().unwrap();
                    obj["knowledge_count"] = serde_json::json!(ks.entry_count());
                }

                // Lifecycle state from state machine
                if let Some(ref sm) = ctx.state_machine {
                    obj["lifecycle_state"] = serde_json::json!(sm.current);
                }
            }
        }
        obj
    }
}

// ── Instance Registry ───────────────────────────────────────────────────────

/// Detached-agent tracking for one run owner, or for work with no owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DetachedKey {
    Owner(Uuid),
    Ownerless,
}

fn detached_key(owner: Option<&RunOwner>) -> DetachedKey {
    match owner {
        Some(owner) => DetachedKey::Owner(owner.id()),
        None => DetachedKey::Ownerless,
    }
}

/// The four detached values of one owner, held under the registry lock (#651).
struct DetachedState {
    detached: Vec<tokio::task::JoinHandle<Result<(), RuntimeError>>>,
    /// Finished detached handles moved out of `detached` so the system can
    /// await them without losing a terminal child error (#602).
    detached_finished: Vec<tokio::task::JoinHandle<Result<(), RuntimeError>>>,
    /// First terminal error of a finished detached child.
    detached_terminal_error: Option<RuntimeError>,
}

impl DetachedState {
    fn new() -> Self {
        Self {
            detached: Vec::new(),
            detached_finished: Vec::new(),
            detached_terminal_error: None,
        }
    }
}

/// Registry of all living agent instances, supporting lookup by ID, name, or alias.
pub struct InstanceRegistry {
    by_id: HashMap<Uuid, InstanceInfo>,
    by_name: HashMap<String, Vec<Uuid>>,
    by_alias: HashMap<String, Uuid>,
    /// Version counter bumped on registry membership/status changes, so a
    /// waiter can observe an ending instance leaving without polling.
    changes: watch::Sender<u64>,
    /// Detached-agent tracking per run owner, plus one entry for work with no
    /// owner (#651): a system run must not end while any of its own detached
    /// spawns is still running, so the spawn site records the handle here.
    /// An entry is removed when its owner ends, so a long-lived registry
    /// does not retain finished handles for runs that are gone.
    detached: HashMap<DetachedKey, DetachedState>,
    /// Owners whose detached tracking has closed (normal completion) or whose
    /// entry a terminal stop dropped: later handles for them are dropped
    /// instead of retained, so they run unobserved and are never aborted by
    /// the shutdown path (#624). Kept separate from `detached` so a closed
    /// owner leaves no entry behind.
    detached_closed: HashSet<DetachedKey>,
}

/// Thread-safe shared reference to the instance registry.
pub type SharedInstanceRegistry = Arc<tokio::sync::RwLock<InstanceRegistry>>;

impl Default for InstanceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl InstanceRegistry {
    pub fn new() -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            by_id: HashMap::new(),
            by_name: HashMap::new(),
            by_alias: HashMap::new(),
            changes,
            detached: HashMap::new(),
            detached_closed: HashSet::new(),
        }
    }

    fn note_change(&self) {
        self.changes.send_modify(|version| {
            *version = version.wrapping_add(1);
        });
    }

    /// Watch registry changes. Create the receiver before releasing the guard
    /// used to observe an ending instance so no unregister can be missed.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn detached_entry(&mut self, key: DetachedKey) -> Option<&mut DetachedState> {
        self.detached.get_mut(&key)
    }

    /// The entry for a live owner, creating it on first use. `None` when the
    /// owner is closed or stopped: such handles are dropped, not retained.
    fn detached_entry_live(&mut self, owner: Option<&RunOwner>) -> Option<&mut DetachedState> {
        let key = detached_key(owner);
        if self.detached_closed.contains(&key) {
            return None;
        }
        if owner.is_some_and(RunOwner::is_stopped) {
            return None;
        }
        Some(self.detached.entry(key).or_insert_with(DetachedState::new))
    }

    /// Remove the owner's entry and close its tracking, so nothing tracked
    /// for it afterwards is retained.
    fn close_detached_key(&mut self, key: DetachedKey) {
        self.detached_closed.insert(key);
        self.detached.remove(&key);
    }

    /// Record a fire-and-forget spawn (issue #546) so the run can wait for it.
    /// Finished handles of this owner are pruned first: only `System::start`'s
    /// wait loop calls `detached_running`, so without this a long-lived
    /// server (`forge serve`, one child per request) would grow the list for
    /// its whole life.
    /// Finished handles are kept for the system to await, so their result —
    /// including a terminal error — is not lost (#602).
    pub fn track_detached(
        &mut self,
        owner: Option<&RunOwner>,
        handle: tokio::task::JoinHandle<Result<(), RuntimeError>>,
    ) {
        let Some(state) = self.detached_entry_live(owner) else {
            // Dropping a JoinHandle detaches the task; it keeps running.
            return;
        };
        Self::prune_detached_state(state);
        state.detached.push(handle);
        self.note_change();
    }

    /// Close detached tracking once the system monitor has consumed every
    /// tracked handle for this owner and is about to exit (#624). A handle
    /// tracked after this is neither retained nor aborted, and the owner's
    /// entry is removed.
    pub fn close_detached(&mut self, owner: Option<&RunOwner>) {
        self.close_detached_key(detached_key(owner));
    }

    /// Drop the owner's detached entry after a terminal stop (#651). The
    /// owner has been sealed, so its tasks are already stopping; dropping the
    /// handles here loses nothing the stop did not already end, and later
    /// handles for this owner are dropped as with `close_detached`.
    pub fn drop_detached(&mut self, owner: Option<&RunOwner>) {
        self.close_detached_key(detached_key(owner));
    }

    /// How many tracked detached spawns of this owner are still running.
    /// Finished handles move out of the running list so it does not grow for
    /// the life of the run; the system awaits them from the finished list.
    pub fn detached_running(&mut self, owner: Option<&RunOwner>) -> usize {
        let Some(state) = self.detached_entry(detached_key(owner)) else {
            return 0;
        };
        Self::prune_detached_state(state);
        state.detached.len()
    }

    /// Move finished handles into the list the system awaits. Keeping them
    /// separate preserves their results across pruning (#602).
    fn prune_detached_state(state: &mut DetachedState) {
        let mut running = Vec::with_capacity(state.detached.len());
        for handle in state.detached.drain(..) {
            if handle.is_finished() {
                state.detached_finished.push(handle);
            } else {
                running.push(handle);
            }
        }
        state.detached = running;
    }

    /// Hand finished detached handles to the system monitor. They are already
    /// finished, so awaiting them does not block.
    pub fn take_detached_finished(
        &mut self,
        owner: Option<&RunOwner>,
    ) -> Vec<tokio::task::JoinHandle<Result<(), RuntimeError>>> {
        let Some(state) = self.detached_entry(detached_key(owner)) else {
            return Vec::new();
        };
        Self::prune_detached_state(state);
        std::mem::take(&mut state.detached_finished)
    }

    /// Keep the first terminal detached child error (budget, retry limit, inbox
    /// overflow, or a fatal state error). Ordinary errors and aborted tasks
    /// stay discarded as before.
    pub fn record_detached_result(
        &mut self,
        owner: Option<&RunOwner>,
        result: Result<Result<(), RuntimeError>, tokio::task::JoinError>,
    ) {
        // Create the entry when live: results queued in `RunState` while the
        // lock was held (#844) can arrive before any handle was tracked.
        // `detached_entry_live` refuses closed and stopped owners, so a
        // dropped entry never comes back.
        let Some(state) = self.detached_entry_live(owner) else {
            return;
        };
        if let Ok(Err(e)) = result {
            if detached_terminal(&e) && state.detached_terminal_error.is_none() {
                state.detached_terminal_error = Some(e);
            }
        }
    }

    /// Take the stored detached terminal error, if one finished child raised it.
    pub fn take_detached_terminal_error(
        &mut self,
        owner: Option<&RunOwner>,
    ) -> Option<RuntimeError> {
        self.detached_entry(detached_key(owner))
            .and_then(|state| state.detached_terminal_error.take())
    }

    /// Whether a finished detached handle is waiting for the system to await it.
    pub fn has_finished_detached(&self, owner: Option<&RunOwner>) -> bool {
        self.detached
            .get(&detached_key(owner))
            .is_some_and(|state| !state.detached_finished.is_empty())
    }

    /// Abort every tracked detached spawn and return the handles so the
    /// caller can await their termination when the system stops on an error.
    /// Whole-registry cleanup: every owner's entry is closed and drained.
    pub fn abort_detached(&mut self) -> Vec<tokio::task::JoinHandle<Result<(), RuntimeError>>> {
        let mut handles = Vec::new();
        for (key, mut state) in self.detached.drain() {
            self.detached_closed.insert(key);
            handles.append(&mut state.detached);
            handles.append(&mut state.detached_finished);
        }
        for handle in &handles {
            handle.abort();
        }
        handles
    }

    #[cfg(test)]
    fn has_detached_entry(&self, owner: Option<&RunOwner>) -> bool {
        self.detached.contains_key(&detached_key(owner))
    }

    /// Register a new agent instance with an optional alias. Returns the generated instance ID.
    pub fn register(&mut self, agent_name: &str, alias: Option<&str>) -> Uuid {
        self.register_inner(None, agent_name, alias, None)
    }

    /// Register an agent instance under a caller-supplied ID.
    pub fn register_with_id(&mut self, id: Uuid, agent_name: &str, alias: Option<&str>) -> Uuid {
        self.register_inner(Some(id), agent_name, alias, None)
    }

    /// Register a new agent instance with a shared AgentContext for deep introspection.
    pub fn register_with_context(
        &mut self,
        agent_name: &str,
        alias: Option<&str>,
        context: Arc<Mutex<AgentContext>>,
    ) -> Uuid {
        self.register_inner(None, agent_name, alias, Some(context))
    }

    /// Register an agent instance under a caller-supplied ID with a shared context.
    pub fn register_with_id_with_context(
        &mut self,
        id: Uuid,
        agent_name: &str,
        alias: Option<&str>,
        context: Arc<Mutex<AgentContext>>,
    ) -> Uuid {
        self.register_inner(Some(id), agent_name, alias, Some(context))
    }

    /// Register an agent instance under a caller-supplied ID with a shared
    /// context and the process-owned shared state (#768).
    pub fn register_with_id_with_context_and_state(
        &mut self,
        id: Uuid,
        agent_name: &str,
        alias: Option<&str>,
        context: Arc<Mutex<AgentContext>>,
        process_state: SharedProcessState,
    ) -> Uuid {
        self.register_full(
            Some(id),
            agent_name,
            alias,
            Some(context),
            Some(process_state),
        )
    }

    /// Register an agent instance under a caller-supplied ID with the
    /// process-owned shared state (#768).
    pub fn register_with_id_with_state(
        &mut self,
        id: Uuid,
        agent_name: &str,
        alias: Option<&str>,
        process_state: SharedProcessState,
    ) -> Uuid {
        self.register_full(Some(id), agent_name, alias, None, Some(process_state))
    }

    fn register_inner(
        &mut self,
        id: Option<Uuid>,
        agent_name: &str,
        alias: Option<&str>,
        context: Option<Arc<Mutex<AgentContext>>>,
    ) -> Uuid {
        self.register_full(id, agent_name, alias, context, None)
    }

    fn register_full(
        &mut self,
        id: Option<Uuid>,
        agent_name: &str,
        alias: Option<&str>,
        context: Option<Arc<Mutex<AgentContext>>>,
        process_state: Option<SharedProcessState>,
    ) -> Uuid {
        let id = id.unwrap_or_else(Uuid::new_v4);
        if self.by_id.contains_key(&id) {
            self.unregister(&id);
        }
        let info = InstanceInfo {
            instance_id: id,
            agent_name: agent_name.to_string(),
            alias: alias.map(|s| s.to_string()),
            lifecycle_state: None,
            spawned_at: Instant::now(),
            status: InstanceStatus::Running,
            process_state: process_state.unwrap_or_else(SharedProcessState::running),
            context,
        };
        self.by_id.insert(id, info);
        self.by_name
            .entry(agent_name.to_string())
            .or_default()
            .push(id);
        if let Some(a) = alias {
            self.by_alias.insert(a.to_string(), id);
        }
        self.note_change();
        self.prune_ended(&id);
        id
    }

    /// Drop the oldest ended entries, never the one just registered, until at
    /// most the cap of ended entries is left. `unregister` removes names,
    /// aliases and the retained worktree information together.
    fn prune_ended(&mut self, keep: &Uuid) {
        if self.by_id.len() <= MAX_ENDED_INSTANCES {
            return;
        }
        let mut ended: Vec<(Instant, Uuid)> = self
            .by_id
            .iter()
            .filter(|(_, info)| info.process_state() == ProcessState::Ended)
            .map(|(id, info)| (info.spawned_at, *id))
            .collect();
        let excess = ended.len().saturating_sub(MAX_ENDED_INSTANCES);
        if excess == 0 {
            return;
        }
        ended.sort_by_key(|(spawned_at, _)| *spawned_at);
        for (_, id) in ended.into_iter().filter(|(_, id)| id != keep).take(excess) {
            self.unregister(&id);
        }
    }

    /// Unregister an agent instance by ID. Cleans up all maps.
    pub fn unregister(&mut self, instance_id: &Uuid) {
        if let Some(info) = self.by_id.remove(instance_id) {
            if let Some(ids) = self.by_name.get_mut(&info.agent_name) {
                ids.retain(|id| id != instance_id);
                if ids.is_empty() {
                    self.by_name.remove(&info.agent_name);
                }
            }
            if let Some(ref alias) = info.alias {
                if self.by_alias.get(alias) == Some(instance_id) {
                    self.by_alias.remove(alias);
                }
            }
            self.note_change();
        }
    }

    fn with_status(&self, mut info: InstanceInfo) -> InstanceInfo {
        info.status = match info.process_state.get() {
            ProcessState::Running => InstanceStatus::Running,
            ProcessState::Stopping => InstanceStatus::Stopping,
            ProcessState::Ended => InstanceStatus::Ended,
        };
        info
    }

    /// Find a single instance by its alias.
    pub fn find_by_alias(&self, alias: &str) -> Option<InstanceInfo> {
        self.by_alias
            .get(alias)
            .and_then(|id| self.by_id.get(id).cloned())
            .map(|info| self.with_status(info))
    }

    /// Update the lifecycle state of an instance.
    pub fn update_lifecycle(&mut self, instance_id: &Uuid, state: &str) {
        if let Some(info) = self.by_id.get_mut(instance_id) {
            info.lifecycle_state = Some(state.to_string());
        }
    }

    /// Find all instances with the given agent/template name.
    pub fn find_by_name(&self, name: &str) -> Vec<InstanceInfo> {
        self.by_name
            .get(name)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.by_id.get(id).cloned())
                    .map(|info| self.with_status(info))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Find all instances spawned from a given template (agent declaration name).
    /// Equivalent to `find_by_name` — both look up by the agent declaration name.
    pub fn find_all_by_template(&self, template_name: &str) -> Vec<InstanceInfo> {
        self.find_by_name(template_name)
    }

    /// Return all live instances.
    pub fn find_all(&self) -> Vec<InstanceInfo> {
        self.by_id
            .values()
            .cloned()
            .map(|info| self.with_status(info))
            .collect()
    }

    /// Look up a single instance by ID.
    pub fn get(&self, id: &Uuid) -> Option<InstanceInfo> {
        self.by_id
            .get(id)
            .cloned()
            .map(|info| self.with_status(info))
    }

    /// Number of registered instances.
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Number of registered instances that have not ended; a stopping
    /// instance still counts toward `max_agents`.
    pub fn active_count(&self) -> usize {
        self.by_id
            .values()
            .filter(|info| info.process_state.get() != ProcessState::Ended)
            .count()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_find_by_name() {
        let mut reg = InstanceRegistry::new();
        let id = reg.register("greeter", None);

        let found = reg.find_by_name("greeter");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id, id);
        assert_eq!(found[0].agent_name, "greeter");
        assert_eq!(found[0].status, InstanceStatus::Running);
    }

    #[test]
    fn register_multiple_same_name() {
        let mut reg = InstanceRegistry::new();
        let id1 = reg.register("worker", None);
        let id2 = reg.register("worker", None);
        assert_ne!(id1, id2);

        let found = reg.find_by_name("worker");
        assert_eq!(found.len(), 2);
        assert_eq!(reg.len(), 2);
    }

    #[test]
    fn unregister_cleans_both_maps() {
        let mut reg = InstanceRegistry::new();
        let id1 = reg.register("worker", None);
        let id2 = reg.register("worker", None);

        reg.unregister(&id1);
        assert_eq!(reg.len(), 1);
        assert!(reg.get(&id1).is_none());
        assert!(reg.get(&id2).is_some());

        let found = reg.find_by_name("worker");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id, id2);
    }

    #[test]
    fn unregister_last_removes_name_entry() {
        let mut reg = InstanceRegistry::new();
        let id = reg.register("solo", None);

        reg.unregister(&id);
        assert!(reg.is_empty());
        assert!(reg.find_by_name("solo").is_empty());
    }

    #[test]
    fn find_by_name_empty() {
        let reg = InstanceRegistry::new();
        assert!(reg.find_by_name("nonexistent").is_empty());
    }

    #[test]
    fn find_all_returns_all_instances() {
        let mut reg = InstanceRegistry::new();
        reg.register("alpha", None);
        reg.register("beta", None);
        reg.register("alpha", None);

        assert_eq!(reg.find_all().len(), 3);
    }

    #[test]
    fn register_with_alias() {
        let mut reg = InstanceRegistry::new();
        let id = reg.register("worker", Some("room_42_bot"));

        let found = reg.find_by_alias("room_42_bot");
        assert!(found.is_some());
        let info = found.unwrap();
        assert_eq!(info.instance_id, id);
        assert_eq!(info.alias.as_deref(), Some("room_42_bot"));
    }

    #[test]
    fn register_with_id_stores_given_id_and_alias_lookup_finds_it() {
        let mut reg = InstanceRegistry::new();
        let id = Uuid::new_v4();
        let returned = reg.register_with_id(id, "worker", Some("given_id_bot"));

        assert_eq!(returned, id);
        let info = reg.get(&id).expect("stored under given id");
        assert_eq!(info.instance_id, id);
        assert_eq!(info.agent_name, "worker");

        let by_alias = reg.find_by_alias("given_id_bot").expect("alias lookup");
        assert_eq!(by_alias.instance_id, id);
    }

    #[test]
    fn register_with_id_with_state_stores_given_id_and_state() {
        let mut reg = InstanceRegistry::new();
        let id = Uuid::new_v4();
        let state = SharedProcessState::running();
        let returned =
            reg.register_with_id_with_state(id, "worker", Some("state_bot"), state.clone());

        assert_eq!(returned, id);
        let info = reg.find_by_alias("state_bot").expect("alias lookup");
        assert_eq!(info.instance_id, id);
        state.mark_ended();
        assert_eq!(
            reg.find_by_alias("state_bot").expect("alias lookup").status,
            InstanceStatus::Ended
        );
    }

    #[test]
    fn registering_same_id_twice_keeps_one_entry() {
        let mut reg = InstanceRegistry::new();
        let id = Uuid::new_v4();
        reg.register_with_id(id, "worker", None);
        reg.register_with_id(id, "worker", None);

        let found = reg.find_by_name("worker");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id, id);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn re_registering_id_under_new_name_clears_old_name() {
        let mut reg = InstanceRegistry::new();
        let id = Uuid::new_v4();
        reg.register_with_id(id, "old_name", Some("old_alias"));
        reg.register_with_id(id, "new_name", Some("new_alias"));

        assert!(reg.find_by_name("old_name").is_empty());
        assert!(reg.find_by_alias("old_alias").is_none());
        let found = reg.find_by_name("new_name");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id, id);
        assert_eq!(reg.find_by_alias("new_alias").unwrap().instance_id, id);
    }

    #[test]
    fn unregistering_id_keeps_alias_owned_by_another_instance() {
        let mut reg = InstanceRegistry::new();
        let first = reg.register_with_id(Uuid::new_v4(), "worker", Some("shared"));
        let second = reg.register_with_id(Uuid::new_v4(), "worker", Some("shared"));

        reg.unregister(&first);

        let found = reg
            .find_by_alias("shared")
            .expect("alias still maps to second");
        assert_eq!(found.instance_id, second);
    }

    #[test]
    fn find_by_alias_not_found() {
        let reg = InstanceRegistry::new();
        assert!(reg.find_by_alias("nonexistent").is_none());
    }

    #[test]
    fn unregister_cleans_alias() {
        let mut reg = InstanceRegistry::new();
        let id = reg.register("worker", Some("my_alias"));
        assert!(reg.find_by_alias("my_alias").is_some());

        reg.unregister(&id);
        assert!(reg.find_by_alias("my_alias").is_none());
    }

    #[test]
    fn update_lifecycle() {
        let mut reg = InstanceRegistry::new();
        let id = reg.register("worker", None);
        assert!(reg.get(&id).unwrap().lifecycle_state.is_none());

        reg.update_lifecycle(&id, "expert");
        assert_eq!(
            reg.get(&id).unwrap().lifecycle_state.as_deref(),
            Some("expert")
        );
    }

    #[test]
    fn unregister_nonexistent_is_noop() {
        let mut reg = InstanceRegistry::new();
        reg.register("a", None);
        reg.unregister(&Uuid::new_v4());
        assert_eq!(reg.len(), 1);
    }

    /// #546 review: `track_detached` must not accumulate dead handles — a
    /// server tracks one child per request and never runs a system wait loop.
    #[tokio::test]
    async fn track_detached_prunes_finished_handles() {
        let mut reg = InstanceRegistry::new();

        for _ in 0..3 {
            let finished = tokio::spawn(async { Ok(()) });
            while !finished.is_finished() {
                tokio::task::yield_now().await;
            }
            reg.track_detached(None, finished);
        }

        let running = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(None, running);

        assert_eq!(reg.detached_running(None), 1);
    }

    /// #624 decision 9: after the system monitor closes detached tracking, a
    /// later handle is dropped (the task keeps running) and the finished list
    /// stays empty.
    #[tokio::test]
    async fn track_detached_after_close_drops_handle_and_keeps_lists_empty() {
        let mut reg = InstanceRegistry::new();
        reg.close_detached(None);

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_flag = ran.clone();
        let handle = tokio::spawn(async move {
            ran_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        reg.track_detached(None, handle);

        assert_eq!(reg.detached_running(None), 0);
        assert!(!reg.has_finished_detached(None));
        assert!(reg.take_detached_finished(None).is_empty());
        assert!(reg.abort_detached().is_empty());

        while !ran.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    }

    /// #624 follow-up: error teardown closes detached tracking, so a handle
    /// tracked after `abort_detached` is not retained.
    #[tokio::test]
    async fn track_detached_after_abort_retains_nothing() {
        let mut reg = InstanceRegistry::new();
        let running = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(None, running);
        let aborted = reg.abort_detached();
        assert_eq!(aborted.len(), 1);

        let later = tokio::spawn(async { Ok(()) });
        reg.track_detached(None, later);
        assert_eq!(reg.detached_running(None), 0);
        assert!(!reg.has_finished_detached(None));
        assert!(reg.take_detached_finished(None).is_empty());
        assert!(reg.abort_detached().is_empty());

        for handle in aborted {
            let _ = handle.await;
        }
    }

    /// #615: pruning a finished detached handle into the finished list keeps
    /// its fatal state error.
    #[tokio::test]
    async fn finished_detached_storage_error_survives_pruning() {
        let mut reg = InstanceRegistry::new();
        let first = tokio::spawn(async {
            Err::<(), RuntimeError>(RuntimeError::Storage {
                key: "agent:worker:memory".to_string(),
                message: "disk unavailable".to_string(),
            })
        });
        while !first.is_finished() {
            tokio::task::yield_now().await;
        }
        reg.track_detached(None, first);

        let second = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(None, second);
        assert_eq!(reg.detached_running(None), 1);

        let finished = reg.take_detached_finished(None);
        assert_eq!(finished.len(), 1);
        for handle in finished {
            reg.record_detached_result(None, handle.await);
        }
        let err = reg
            .take_detached_terminal_error(None)
            .expect("the finished child's storage error must survive pruning");
        assert!(
            matches!(err, RuntimeError::Storage { ref key, .. } if key == "agent:worker:memory"),
            "unexpected error: {err:?}"
        );
        reg.abort_detached();
    }

    /// Control: an ordinary finished detached error stays discarded.
    #[tokio::test]
    async fn finished_detached_ordinary_error_is_not_terminal() {
        let mut reg = InstanceRegistry::new();
        let first = tokio::spawn(async {
            Err::<(), RuntimeError>(RuntimeError::LLMError("ordinary".to_string()))
        });
        while !first.is_finished() {
            tokio::task::yield_now().await;
        }
        reg.track_detached(None, first);
        let finished = reg.take_detached_finished(None);
        for handle in finished {
            reg.record_detached_result(None, handle.await);
        }
        assert!(reg.take_detached_terminal_error(None).is_none());
        reg.abort_detached();
    }

    /// #651: detached tracking is per owner. B's child fails with a budget
    /// error while A's child still runs; A's normal end closes only A's
    /// entry, B's error still reaches B, and a terminal stop of A drops A's
    /// entry while B's stays.
    #[tokio::test]
    async fn detached_tracking_is_per_owner() {
        use crate::runtime::task_owner::RunOwner;

        let mut reg = InstanceRegistry::new();
        let owner_a = RunOwner::new();
        let owner_b = RunOwner::new();

        let b_child = tokio::spawn(async {
            Err::<(), RuntimeError>(RuntimeError::BudgetExceeded {
                spent: 2.0,
                budget: 1.0,
            })
        });
        while !b_child.is_finished() {
            tokio::task::yield_now().await;
        }
        reg.track_detached(Some(&owner_b), b_child);

        let a_child = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(Some(&owner_a), a_child);
        assert_eq!(reg.detached_running(Some(&owner_a)), 1);
        assert_eq!(reg.detached_running(Some(&owner_b)), 0);

        // A ends normally: only A's entry closes.
        reg.close_detached(Some(&owner_a));
        assert!(!reg.has_detached_entry(Some(&owner_a)));
        assert!(reg.has_detached_entry(Some(&owner_b)));

        let finished = reg.take_detached_finished(Some(&owner_b));
        assert_eq!(finished.len(), 1);
        for handle in finished {
            reg.record_detached_result(Some(&owner_b), handle.await);
        }
        assert!(
            matches!(
                reg.take_detached_terminal_error(Some(&owner_b)),
                Some(RuntimeError::BudgetExceeded { .. })
            ),
            "B must get its own child's budget error"
        );
        assert!(reg.take_detached_terminal_error(Some(&owner_a)).is_none());

        // A handle tracked for A after its close is dropped, not retained.
        let later_a = tokio::spawn(async { Ok(()) });
        reg.track_detached(Some(&owner_a), later_a);
        assert_eq!(reg.detached_running(Some(&owner_a)), 0);
        assert!(!reg.has_detached_entry(Some(&owner_a)));

        // Terminal stop of A drops A's entry; B's entry stays.
        let stop_a = RunOwner::new();
        let stay_b = RunOwner::new();
        let _stop_child = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(Some(&stop_a), _stop_child);
        let _stay_child = tokio::spawn(std::future::pending::<Result<(), RuntimeError>>());
        reg.track_detached(Some(&stay_b), _stay_child);
        assert!(reg.has_detached_entry(Some(&stop_a)));
        reg.drop_detached(Some(&stop_a));
        assert!(!reg.has_detached_entry(Some(&stop_a)));
        assert!(reg.has_detached_entry(Some(&stay_b)));
        assert_eq!(reg.detached_running(Some(&stay_b)), 1);
        let later_stop = tokio::spawn(async { Ok(()) });
        reg.track_detached(Some(&stop_a), later_stop);
        assert_eq!(reg.detached_running(Some(&stop_a)), 0);
        assert!(!reg.has_detached_entry(Some(&stop_a)));

        // A sealed owner accepts no tracking either.
        let sealed = RunOwner::new();
        sealed.seal();
        let sealed_child = tokio::spawn(async { Ok(()) });
        reg.track_detached(Some(&sealed), sealed_child);
        assert!(!reg.has_detached_entry(Some(&sealed)));

        reg.abort_detached();
    }

    fn register_with_state(
        reg: &mut InstanceRegistry,
        name: &str,
        alias: Option<&str>,
        state: SharedProcessState,
    ) -> Uuid {
        let id = Uuid::new_v4();
        reg.register_with_id_with_state(id, name, alias, state);
        id
    }

    fn register_ended(reg: &mut InstanceRegistry, name: &str, alias: Option<&str>) -> Uuid {
        let state = SharedProcessState::running();
        let id = register_with_state(reg, name, alias, state.clone());
        state.mark_ended();
        id
    }

    /// #786: more than the cap of ended entries drops the oldest ones and
    /// cleans up their names and aliases.
    #[test]
    fn ended_entries_beyond_cap_drop_oldest_and_keep_newest() {
        let mut reg = InstanceRegistry::new();
        let total = MAX_ENDED_INSTANCES + 5;
        let ids: Vec<Uuid> = (0..total)
            .map(|i| register_ended(&mut reg, "worker", Some(&format!("w_{i}"))))
            .collect();

        assert_eq!(reg.len(), MAX_ENDED_INSTANCES + 1);
        assert_eq!(reg.find_by_name("worker").len(), MAX_ENDED_INSTANCES + 1);
        let dropped = total - (MAX_ENDED_INSTANCES + 1);
        for (i, id) in ids.iter().enumerate() {
            let alias = format!("w_{i}");
            if i < dropped {
                assert!(
                    reg.get(id).is_none(),
                    "oldest ended entry {i} must be dropped"
                );
                assert!(
                    reg.find_by_alias(&alias).is_none(),
                    "dropped entry {i} alias must be cleaned up"
                );
            } else {
                assert!(reg.get(id).is_some(), "recent ended entry {i} must remain");
                assert_eq!(reg.find_by_alias(&alias).unwrap().instance_id, *id);
            }
        }
    }

    /// #786: the instance just registered is never dropped, even if it is
    /// already ended.
    #[test]
    fn just_registered_ended_entry_is_never_dropped() {
        let mut reg = InstanceRegistry::new();
        for i in 0..MAX_ENDED_INSTANCES {
            register_ended(&mut reg, "worker", Some(&format!("old_{i}")));
        }

        let state = SharedProcessState::running();
        state.mark_ended();
        let id = register_with_state(&mut reg, "worker", Some("newest"), state);

        assert_eq!(reg.len(), MAX_ENDED_INSTANCES);
        assert!(
            reg.get(&id).is_some(),
            "the just-registered ended entry must stay"
        );
        assert_eq!(reg.find_by_alias("newest").unwrap().instance_id, id);
        assert!(
            reg.find_by_alias("old_0").is_none(),
            "the oldest ended entry must be dropped instead"
        );
    }

    /// #786: running and stopping entries are never dropped to make room.
    #[test]
    fn running_and_stopping_entries_stay_when_ended_entries_are_dropped() {
        let mut reg = InstanceRegistry::new();
        let running = register_with_state(
            &mut reg,
            "live",
            Some("live_alias"),
            SharedProcessState::running(),
        );
        let stopping_state = SharedProcessState::running();
        stopping_state.mark_stopping();
        let stopping = register_with_state(
            &mut reg,
            "live",
            Some("stopping_alias"),
            stopping_state.clone(),
        );
        for i in 0..(MAX_ENDED_INSTANCES + 5) {
            register_ended(&mut reg, "worker", Some(&format!("w_{i}")));
        }

        assert_eq!(reg.len(), MAX_ENDED_INSTANCES + 3);
        assert_eq!(reg.get(&running).unwrap().status, InstanceStatus::Running);
        assert_eq!(reg.get(&stopping).unwrap().status, InstanceStatus::Stopping);
        assert_eq!(stopping_state.get(), ProcessState::Stopping);
        assert_eq!(
            reg.find_by_alias("live_alias").unwrap().instance_id,
            running
        );
        assert_eq!(
            reg.find_by_alias("stopping_alias").unwrap().instance_id,
            stopping
        );
        assert_eq!(reg.find_by_name("worker").len(), MAX_ENDED_INSTANCES + 1);
        assert!(reg.find_by_alias("w_0").is_none());
        assert!(reg
            .find_by_alias(&format!("w_{}", MAX_ENDED_INSTANCES + 4))
            .is_some());
    }

    /// #786: running entries do not count toward the cap, so more running
    /// entries than the cap must not evict ended ones.
    #[test]
    fn ended_entries_stay_when_running_entries_exceed_the_cap() {
        let mut reg = InstanceRegistry::new();
        for _ in 0..(MAX_ENDED_INSTANCES + 5) {
            register_with_state(&mut reg, "live", None, SharedProcessState::running());
        }
        let ended: Vec<Uuid> = (0..3)
            .map(|i| register_ended(&mut reg, "worker", Some(&format!("w_{i}"))))
            .collect();

        assert_eq!(reg.find_by_name("live").len(), MAX_ENDED_INSTANCES + 5);
        assert_eq!(reg.find_by_name("worker").len(), 3);
        for (i, id) in ended.iter().enumerate() {
            assert!(
                reg.get(id).is_some(),
                "ended entry {i} must stay when running entries exceed the cap"
            );
            assert_eq!(
                reg.find_by_alias(&format!("w_{i}"))
                    .expect("ended alias stays findable")
                    .instance_id,
                *id
            );
        }
    }

    /// #786: evicting an old ended instance must leave an alias that a newer
    /// instance has taken over pointing at the newer one.
    #[test]
    fn evicting_old_ended_entry_keeps_alias_taken_by_newer_instance() {
        let mut reg = InstanceRegistry::new();
        let old = register_ended(&mut reg, "worker", Some("shared"));
        let newer = register_with_state(
            &mut reg,
            "worker",
            Some("shared"),
            SharedProcessState::running(),
        );
        for i in 0..(MAX_ENDED_INSTANCES + 1) {
            register_ended(&mut reg, "worker", Some(&format!("w_{i}")));
        }

        assert!(
            reg.get(&old).is_none(),
            "the older ended entry must be evicted"
        );
        assert_eq!(
            reg.find_by_alias("shared")
                .expect("the newer instance owns the alias")
                .instance_id,
            newer
        );
        assert_eq!(reg.get(&newer).unwrap().status, InstanceStatus::Running);
    }

    /// #786: real detached children spawned from an agent handler stay bounded
    /// while the newest ended ones remain findable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_spawned_ended_children_stay_bounded() {
        use crate::ast::TopLevel;
        use crate::llm::registry::ProviderRegistry;
        use crate::runtime::confidence::{ConfidentValue, Value};
        use crate::runtime::event_bus::{EventBus, EventPayload};
        use crate::runtime::system::SystemRuntime;

        let total = MAX_ENDED_INSTANCES * 2;
        let source = format!(
            r#"event Go
  n: Number

agent child
  on start
    say "child-done"

agent parent
  subscribe Go
  on Go(n: Number)
    spawn child as "c_{{n}}"
    if n >= {total}
      retire

system bounded
  use
    p: parent
"#
        );
        let program = crate::parser::parse(&source).expect("test source must parse");
        let system_decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::System(s) => Some(s.clone()),
                _ => None,
            })
            .expect("source must declare a system");
        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let providers = Arc::new(ProviderRegistry::new("mock"));
        let runtime = SystemRuntime::new(&system_decl, &program, providers, None, None)
            .expect("system builds")
            .with_shared_infrastructure(bus.clone(), registry.clone());
        let system = tokio::spawn(async move { runtime.start().await });

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if bus.read().await.subscriber_count("Go") > 0
                    && !registry.read().await.find_by_name("parent").is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("parent must subscribe before events are published");

        let mut seen = std::collections::HashSet::new();
        for i in 1..=total {
            {
                let reg = registry.read().await;
                for info in reg.find_all() {
                    seen.insert(info.instance_id);
                }
            }
            let mut fields = HashMap::new();
            fields.insert(
                "n".to_string(),
                ConfidentValue::deterministic(Value::Number(i as f64)),
            );
            let payload = EventPayload {
                event_name: "Go".to_string(),
                args: Vec::new(),
                source_agent: "test".to_string(),
                fields,
            };
            assert_eq!(
                bus.read().await.publish(&payload),
                1,
                "parent must handle Go {i}"
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let ended_new = {
                        let reg = registry.read().await;
                        reg.find_by_name("child").into_iter().any(|info| {
                            info.process_state() == ProcessState::Ended
                                && !seen.contains(&info.instance_id)
                        })
                    };
                    if ended_new {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("child {i} must finish"));
            let reg = registry.read().await;
            for info in reg.find_all() {
                seen.insert(info.instance_id);
            }
        }

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), system)
            .await
            .expect("system must finish")
            .expect("system task join");
        assert!(result.is_ok(), "system failed: {result:?}");

        let reg = registry.read().await;
        let children = reg.find_by_name("child");
        assert!(!children.is_empty(), "recent ended children stay findable");
        assert_eq!(reg.len(), MAX_ENDED_INSTANCES + 1);
        assert_eq!(children.len(), MAX_ENDED_INSTANCES + 1);
        assert!(children
            .iter()
            .all(|info| info.process_state() == ProcessState::Ended));
        assert!(
            reg.find_by_alias("c_1").is_none(),
            "the oldest ended child must be dropped"
        );
        assert!(
            reg.find_by_alias(&format!("c_{total}")).is_some(),
            "the newest ended child must remain"
        );
    }
}
