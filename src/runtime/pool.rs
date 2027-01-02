// FORGE pool executor — issue #12
// Runs N workers concurrently and resolves results via strategy
// (fastest, all, majority, quorum, first).

use std::sync::Arc;

use tokio::task::{JoinError, JoinSet};

use crate::ast::*;
use crate::llm::cost_tracker::{BudgetError, CostTracker};
use crate::llm::registry::ProviderRegistry;
use crate::runtime::agent::{jaccard_similarity, AgentProcess};
use crate::runtime::confidence::{combine_confidence, compare_confidence, ConfidentValue, Value};
use crate::runtime::executor::{is_fatal_state_error, RuntimeError, TaskExecutor};
use crate::runtime::instance_registry::SharedInstanceRegistry;
use crate::runtime::sandbox::WorkDir;
use crate::runtime::task_owner::RunOwner;
use crate::tracer::Tracer;

/// Bound on waiting for aborted workers to end (#664).
const ABORT_WORKER_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Terminal errors end the pool call instead of being treated as a failed
/// worker answer (#602 decision 14, #615): budget exhaustion, an exit, and fatal
/// errors (`Storage`, `DuplicateAgentState`), such as an agent worker whose
/// knowledge store is damaged.
pub fn is_terminal(err: &RuntimeError) -> bool {
    matches!(
        err,
        RuntimeError::BudgetExceeded { .. } | RuntimeError::Exit(_)
    ) || is_fatal_state_error(err)
}

fn budget_runtime_error(tracker: &CostTracker) -> RuntimeError {
    match tracker.budget_error() {
        BudgetError::Exceeded { spent, budget } => RuntimeError::BudgetExceeded { spent, budget },
    }
}

/// A worker's failure reason, in completion order for pool errors (#828).
/// A retired worker gives no answer and a cancelled task is not an error.
fn worker_failure(
    result: &Result<Result<ConfidentValue, RuntimeError>, JoinError>,
) -> Option<String> {
    match result {
        Ok(Err(RuntimeError::RetireSignal)) | Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(e) if e.is_cancelled() => None,
        Err(e) => Some(format!("worker panicked: {}", e)),
    }
}

/// `": <error>"` to append to a pool error, or nothing.
fn reason(first_error: &Option<String>) -> String {
    first_error
        .as_ref()
        .map(|e| format!(": {e}"))
        .unwrap_or_default()
}

// ── Worker kind ──────────────────────────────────────────────────────────────

enum WorkerKind {
    Task(TaskDecl),
    Agent(Box<AgentDecl>),
}

// ── Pool executor ────────────────────────────────────────────────────────────

pub struct PoolExecutor {
    decl: PoolDecl,
    worker_kind: WorkerKind,
    worker_count: usize,
    providers: Arc<ProviderRegistry>,
    tracer: Option<Tracer>,
    program: Program,
    /// Wiring every worker inherits from the executor that owns the pool (#475):
    /// where its `say` lines land, whether they echo to stdout, and which
    /// tracker accumulates its LLM spend. Defaults match a standalone executor
    /// (fresh buffer, echo on, untracked); `forge run --json` overrides them.
    output: Arc<std::sync::Mutex<Vec<String>>>,
    stdout_echo: bool,
    cost_tracker: Option<crate::llm::cost_tracker::CostTracker>,
    /// The caller's skill executor, inherited with the rest of the run's
    /// wiring; `None` keeps workers without skills.
    skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    /// The calling executor's working directory (e.g. an isolated agent's
    /// worktree), inherited so a worker's skills run there too; `None` keeps
    /// workers in the process's current directory.
    working_dir: Option<WorkDir>,
    /// The run's registry and owner, inherited from the executor that owns the
    /// pool (#631): a worker's descendants are then the run's, so `forge run`
    /// waits for them and reads their terminal errors. `None` keeps the old
    /// fire-and-forget wiring for a directly built pool.
    instance_registry: Option<SharedInstanceRegistry>,
    run_owner: Option<RunOwner>,
    /// Caller's active FORGE call depth; workers continue that chain (#821).
    call_depth: usize,
    /// Source text used for runtime call-site locations (#821).
    source: Option<crate::runtime::executor::SourceFiles>,
}

impl PoolExecutor {
    /// Build a pool executor by resolving the worker type against the program.
    pub fn new(
        decl: PoolDecl,
        program: &Program,
        providers: Arc<ProviderRegistry>,
        tracer: Option<Tracer>,
    ) -> Result<Self, RuntimeError> {
        let worker_type = &decl.worker_type.node;
        let worker_count = decl.worker_count.node as usize;

        // Resolve worker kind from program declarations
        let worker_kind = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Task(t) if t.name.node == *worker_type => {
                    Some(WorkerKind::Task(t.clone()))
                }
                TopLevel::Agent(a) if a.name.node == *worker_type => {
                    Some(WorkerKind::Agent(a.clone()))
                }
                _ => None,
            })
            .ok_or_else(|| {
                RuntimeError::PoolError(format!(
                    "pool '{}': worker type '{}' not found as task or agent",
                    decl.name.node, worker_type
                ))
            })?;

        Ok(Self {
            decl,
            worker_kind,
            worker_count,
            providers,
            tracer,
            program: program.clone(),
            output: Arc::new(std::sync::Mutex::new(Vec::new())),
            stdout_echo: true,
            cost_tracker: None,
            skill_executor: None,
            working_dir: None,
            instance_registry: None,
            run_owner: None,
            call_depth: 0,
            source: None,
        })
    }

    /// Share the owning run's `say` buffer, so a worker's `say` line shows up in
    /// `TaskExecutor::outputs()` — and therefore in `forge run --json`'s
    /// `data.output` (#475).
    pub fn with_shared_output(mut self, output: Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        self.output = output;
        self
    }

    /// Echo worker `say` lines to stdout (default `true`). `forge run --json`
    /// passes `false` so only the envelope reaches stdout (#475).
    pub fn with_stdout_echo(mut self, echo: bool) -> Self {
        self.stdout_echo = echo;
        self
    }

    /// Carry the caller's FORGE call depth into pool workers (#821).
    pub(crate) fn with_call_depth(mut self, depth: usize) -> Self {
        self.call_depth = depth;
        self
    }

    /// Carry the owning program's source into pool workers (#821).
    pub(crate) fn with_source_opt(
        mut self,
        source: Option<crate::runtime::executor::SourceFiles>,
    ) -> Self {
        self.source = source;
        self
    }

    /// Accumulate worker LLM spend into the run's tracker (#475). `None` leaves
    /// the workers untracked, matching the spawn sites' wiring.
    pub fn with_cost_tracker_opt(
        mut self,
        tracker: Option<crate::llm::cost_tracker::CostTracker>,
    ) -> Self {
        if let Some(tracker) = tracker {
            self.cost_tracker = Some(tracker);
        }
        self
    }

    /// Let workers inherit the caller's skill executor. `None` leaves them
    /// without one, matching a directly built pool.
    pub fn with_skill_executor_opt(
        mut self,
        skill_executor: Option<Arc<crate::runtime::skill_executor::SkillExecutor>>,
    ) -> Self {
        if let Some(skill_executor) = skill_executor {
            self.skill_executor = Some(skill_executor);
        }
        self
    }

    /// Let workers inherit the calling executor's working directory. `None`
    /// leaves workers in the process's current directory.
    pub fn with_working_dir_opt(mut self, dir: Option<WorkDir>) -> Self {
        if let Some(dir) = dir {
            if let Some(owner) = self.run_owner.as_ref() {
                dir.attach_owner(owner);
            }
            self.working_dir = Some(dir);
        }
        self
    }

    /// Let workers inherit the run's instance registry (#631). `None` leaves
    /// the workers unregistered, matching a standalone pool.
    pub fn with_instance_registry_opt(mut self, registry: Option<SharedInstanceRegistry>) -> Self {
        if let Some(registry) = registry {
            self.instance_registry = Some(registry);
        }
        self
    }

    /// Let workers spawn under the run's owner, so their descendants are
    /// admitted and tracked by the run (#631, #639). `None` spawns workers on
    /// the runtime directly.
    pub fn with_run_owner_opt(mut self, owner: Option<RunOwner>) -> Self {
        if let Some(owner) = owner {
            if let Some(dir) = self.working_dir.as_ref() {
                dir.attach_owner(&owner);
            }
            self.run_owner = Some(owner);
        }
        self
    }

    /// Dispatch work to the pool and resolve via the declared strategy.
    pub async fn send(
        &self,
        event: &str,
        args: Vec<ConfidentValue>,
    ) -> Result<ConfidentValue, RuntimeError> {
        // Decision 15: work arriving after the stop is refused on entry. The
        // refusal is not a worker failure, so no fallback follows it.
        if self
            .run_owner
            .as_ref()
            .is_some_and(|owner| owner.is_stopped())
        {
            return Err(self.refused());
        }
        self.check_budget()?;
        let strategy_name = strategy_label(&self.decl.strategy.node);
        let start = tokio::time::Instant::now();

        if let Some(ref tracer) = self.tracer {
            tracer.pool_send(
                &self.decl.name.node,
                event,
                self.worker_count,
                &strategy_name,
            );
        }

        // Spawn workers. A refused call runs neither the strategy nor the
        // fallback (decision 15).
        let mut join_set = JoinSet::new();
        self.spawn_workers(&mut join_set, event, &args)?;

        // Compute timeout
        let timeout_dur = self
            .decl
            .timeout
            .as_ref()
            .map(|t| ast_duration_to_tokio(&t.node));
        let deadline = timeout_dur.map(|dur| start + dur);

        // Resolve via strategy
        let result = match deadline {
            Some(deadline) => {
                match tokio::time::timeout_at(deadline, self.resolve(&mut join_set)).await {
                    Ok(r) => r,
                    Err(_) => Err(RuntimeError::PoolError(format!(
                        "pool '{}': timeout after {}",
                        self.decl.name.node,
                        format_duration(&self.decl.timeout.as_ref().unwrap().node),
                    ))),
                }
            }
            None => self.resolve(&mut join_set).await,
        };

        // With a budget configured the pool call owns every worker until it
        // finishes or the pool timeout expires; a `proc.exit` ends the call
        // immediately, aborting the remaining workers like a run without a
        // budget (#602 decision 21, #747).
        let mut result = if self.has_budget() && !matches!(&result, Err(RuntimeError::Exit(_))) {
            let remaining_error = self.await_remaining_workers(&mut join_set, deadline).await;
            match result {
                Err(e) if is_terminal(&e) => Err(e),
                other => match remaining_error {
                    Some(e) => Err(e),
                    None => other,
                },
            }
        } else {
            join_set.abort_all();
            self.drain_aborted_workers(&mut join_set).await;
            result
        };
        if self.has_budget() {
            if let Err(e) = self.check_budget() {
                if !matches!(
                    &result,
                    Err(RuntimeError::BudgetExceeded { .. } | RuntimeError::Exit(_))
                ) {
                    result = Err(e);
                }
            }
        }

        // On failure, try fallback
        match result {
            Ok(val) => {
                if let Some(ref tracer) = self.tracer {
                    let agreement = match &val.source {
                        crate::types::ConfidenceSource::ConsensusAgreement(a) => Some(*a),
                        _ => None,
                    };
                    tracer.pool_resolved(&self.decl.name.node, &strategy_name, true, agreement);
                }
                Ok(val)
            }
            Err(e) => {
                if let Some(ref tracer) = self.tracer {
                    tracer.pool_resolved(&self.decl.name.node, &strategy_name, false, None);
                }
                if is_terminal(&e) {
                    return Err(e);
                }
                self.try_fallback(&args).await?.ok_or(e)
            }
        }
    }

    /// Await remaining workers until they finish or the pool deadline expires.
    /// Returns the first terminal error observed, if any. A `proc.exit` from
    /// one of the remaining workers aborts the others and returns at once
    /// (#747).
    async fn await_remaining_workers(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
        deadline: Option<tokio::time::Instant>,
    ) -> Option<RuntimeError> {
        let mut terminal_error = None;
        loop {
            let next = match deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, join_set.join_next()).await {
                        Ok(next) => next,
                        Err(_) => {
                            join_set.abort_all();
                            self.drain_aborted_workers(join_set).await;
                            break;
                        }
                    }
                }
                None => join_set.join_next().await,
            };
            let Some(result) = next else {
                break;
            };
            if let Ok(Err(e)) = result {
                if matches!(&e, RuntimeError::Exit(_)) {
                    join_set.abort_all();
                    self.drain_aborted_workers(join_set).await;
                    return Some(e);
                }
                if is_terminal(&e) && terminal_error.is_none() {
                    terminal_error = Some(e);
                }
            }
        }
        terminal_error
    }

    /// Refuse a pool call or fallback once the shared budget has latched
    /// exhaustion. The zero-limit gate is left to each paid call site so free
    /// workers still run under `max_cost_usd = 0` (#602 decisions 14, 21).
    fn check_budget(&self) -> Result<(), RuntimeError> {
        let Some(ref tracker) = self.cost_tracker else {
            return Ok(());
        };
        if !tracker.is_latched_exhausted() {
            return Ok(());
        }
        if let Some(ref tracer) = self.tracer {
            tracker.attach_tracer(tracer.clone());
        }
        Err(budget_runtime_error(tracker))
    }

    fn has_budget(&self) -> bool {
        self.cost_tracker
            .as_ref()
            .is_some_and(|tracker| tracker.summary().budget_usd.is_some())
    }

    // ── Worker spawning ──────────────────────────────────────────────────────

    /// Spawn the pool's workers, under the run's owner when it has one. A
    /// refusal aborts the workers already started and is reported so the caller
    /// runs neither the remaining workers nor a fallback (decision 15).
    fn spawn_workers(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
        event: &str,
        args: &[ConfidentValue],
    ) -> Result<(), RuntimeError> {
        if let WorkerKind::Agent(agent_decl) = &self.worker_kind {
            if let Some(handler) = handler_for_event(agent_decl, event) {
                let event_decl = declared_event(&self.program, event);
                if let Some((expected, given)) =
                    handler_param_mismatch(event_decl, &handler.params, args.len())
                {
                    return Err(RuntimeError::PoolError(format!(
                        "pool '{}': {}",
                        self.decl.name.node,
                        handler_param_mismatch_message(event, expected, given)
                    )));
                }
            }
        }
        for _ in 0..self.worker_count {
            match &self.worker_kind {
                WorkerKind::Task(task_decl) => {
                    let executor = self.task_executor();
                    let decl = task_decl.clone();
                    let args = args.to_vec();
                    let fut = async move { executor.call_task(&decl, args).await };
                    if !self.spawn_worker(join_set, fut) {
                        return Err(self.worker_refused(join_set));
                    }
                }
                WorkerKind::Agent(agent_decl) => {
                    let decl = agent_decl.as_ref().clone();
                    let providers = self.providers.clone();
                    let tracer = self.tracer.clone();
                    let program = self.program.clone();
                    let output = self.output.clone();
                    let stdout_echo = self.stdout_echo;
                    let cost_tracker = self.cost_tracker.clone();
                    let skill_executor = self.skill_executor.clone();
                    let working_dir = self.working_dir.clone();
                    let registry = self.instance_registry.clone();
                    let owner = self.run_owner.clone();
                    let source = self.source.clone();
                    let event = event.to_string();
                    let args = args.to_vec();
                    let fut = async move {
                        let mut process = AgentProcess::new(
                            decl, None, providers, tracer, program, None, registry, None,
                        )
                        .with_shared_output(output)
                        .with_stdout_echo(stdout_echo)
                        .with_cost_tracker_opt(cost_tracker);
                        if let Some(skill_executor) = skill_executor {
                            process = process.with_skill_executor(skill_executor);
                        }
                        if let Some(dir) = working_dir {
                            process = process.with_working_dir(dir);
                        }
                        if let Some(source) = source {
                            process = process.with_source_files(Some(source));
                        }
                        if let Some(owner) = owner {
                            process = process.with_run_owner(owner);
                        }
                        process
                            .dispatch_positional(&event, args)
                            .await
                            .map(|opt| opt.unwrap_or(ConfidentValue::deterministic(Value::Unit)))
                    };
                    if !self.spawn_worker(join_set, fut) {
                        return Err(self.worker_refused(join_set));
                    }
                }
            }
        }
        Ok(())
    }

    /// Start one worker under the run's owner, or on the runtime when there is
    /// no owner. `false` means the owner refused it.
    fn spawn_worker<T: Send + 'static>(
        &self,
        join_set: &mut JoinSet<T>,
        fut: impl std::future::Future<Output = T> + Send + 'static,
    ) -> bool {
        match self.run_owner.as_ref() {
            Some(owner) => owner.try_spawn_in_set(join_set, fut).is_some(),
            None => {
                join_set.spawn(fut);
                true
            }
        }
    }

    /// The refusal a stopped owner gives: abort what already started, then
    /// report it (decision 15).
    fn worker_refused<T: Send + 'static>(&self, join_set: &mut JoinSet<T>) -> RuntimeError {
        join_set.abort_all();
        self.refused()
    }

    /// Wait for aborted workers to end, bounded to 3 s; their results are
    /// discarded (#664). On a successful run nothing stops a worker that cannot
    /// be cancelled, so it keeps running and is reported.
    async fn drain_aborted_workers<T: 'static>(&self, join_set: &mut JoinSet<T>) {
        let timed_out = tokio::time::timeout(ABORT_WORKER_JOIN_TIMEOUT, async {
            while join_set.join_next().await.is_some() {}
        })
        .await
        .is_err();
        if timed_out {
            eprintln!(
                "warning: pool '{}' returned with {} aborted worker(s) still running",
                self.decl.name.node,
                join_set.len()
            );
        }
    }

    fn refused(&self) -> RuntimeError {
        RuntimeError::PoolError(format!(
            "pool '{}': refused, the run is stopping",
            self.decl.name.node
        ))
    }

    /// The executor a pool task runs under: the run's registry and owner when
    /// the pool inherited them, with a command manager that stops with the run
    /// (#631). The worker and the fallback share it unchanged.
    fn task_executor(&self) -> TaskExecutor {
        let cmd_mgr = std::sync::Arc::new(std::sync::Mutex::new(
            crate::runtime::command_manager::CommandManager::new(),
        ));
        let mut executor = TaskExecutor::new(
            self.program.clone(),
            self.providers.clone(),
            self.tracer.clone(),
        )
        .with_command_manager(cmd_mgr.clone())
        .with_shared_output(self.output.clone())
        .with_stdout_echo(self.stdout_echo)
        .with_cost_tracker_opt(self.cost_tracker.clone())
        .with_call_depth(self.call_depth);
        if let Some(ref source) = self.source {
            executor = executor.with_source_files(Some(source.clone()));
        }
        if let Some(ref registry) = self.instance_registry {
            executor = executor.with_instance_registry(registry.clone());
        }
        if let Some(ref owner) = self.run_owner {
            cmd_mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_owner(owner.clone());
            executor = executor.with_run_owner(owner.clone());
        }
        if let Some(ref skill_executor) = self.skill_executor {
            executor = executor.with_skill_executor(skill_executor.clone());
        }
        if let Some(ref dir) = self.working_dir {
            executor = executor.with_working_dir(dir.clone());
        }
        executor
    }

    // ── Strategy dispatch ────────────────────────────────────────────────────

    async fn resolve(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        match &self.decl.strategy.node {
            PoolStrategy::Fastest => self.resolve_fastest(join_set).await,
            PoolStrategy::All => self.resolve_all(join_set).await,
            PoolStrategy::Majority => self.resolve_majority(join_set).await,
            PoolStrategy::Quorum(n) => self.resolve_quorum(*n as usize, join_set).await,
            PoolStrategy::First(n) => self.resolve_first(*n as usize, join_set).await,
        }
    }

    /// Return the first `.sure()` result; fall back to highest confidence.
    async fn resolve_fastest(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        let mut best: Option<ConfidentValue> = None;
        let mut first_error = None;

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(Ok(cv)) => {
                    if cv.sure() {
                        return Ok(cv);
                    }
                    // Track highest confidence as fallback; a known value
                    // always goes before unknown.
                    if best
                        .as_ref()
                        .is_none_or(|b| compare_confidence(cv.confidence, b.confidence).is_gt())
                    {
                        best = Some(cv);
                    }
                }
                Ok(Err(e)) if is_terminal(&e) => return Err(e),
                other => {
                    if first_error.is_none() {
                        first_error = worker_failure(&other);
                    }
                }
            }
        }

        best.ok_or_else(|| {
            RuntimeError::PoolError(format!(
                "pool '{}': all workers failed{}",
                self.decl.name.node,
                reason(&first_error)
            ))
        })
    }

    /// Collect all results into an array.
    async fn resolve_all(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        let mut results = Vec::new();

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(Ok(cv)) => results.push(cv),
                // A retired worker gave no answer: `all` records `Unit` (#751).
                Ok(Err(RuntimeError::RetireSignal)) => {
                    results.push(ConfidentValue::deterministic(Value::Unit))
                }
                Ok(Err(e)) => return Err(e),
                Err(e) => return Err(RuntimeError::PoolError(format!("worker panicked: {}", e))),
            }
        }

        if results.is_empty() {
            return Err(RuntimeError::PoolError(format!(
                "pool '{}': no results",
                self.decl.name.node
            )));
        }

        let min_conf = results
            .iter()
            .map(|r| r.confidence)
            .fold(Some(1.0_f32), combine_confidence);
        Ok(ConfidentValue::derived(Value::Array(results), min_conf))
    }

    /// Return the majority-agreed answer using text similarity clustering.
    async fn resolve_majority(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        let (results, _first_error) = self.collect_results(join_set).await?;
        let clusters = cluster_by_similarity(&results);
        let total = results.len();

        // Find largest cluster
        let largest = clusters.iter().max_by_key(|c| c.len()).ok_or_else(|| {
            RuntimeError::PoolError(format!(
                "pool '{}': no results to compare",
                self.decl.name.node
            ))
        })?;

        // Always return a consensus value — the agreement ratio determines
        // whether it's .sure(), .unsure(), or .conflicted() downstream.
        let agreement = largest.len() as f32 / total as f32;
        let best_idx = *largest
            .iter()
            .max_by(|&&a, &&b| compare_confidence(results[a].confidence, results[b].confidence))
            .unwrap();
        Ok(ConfidentValue::from_consensus(
            results[best_idx].value.clone(),
            agreement,
        ))
    }

    /// Return when n workers agree on the same answer.
    async fn resolve_quorum(
        &self,
        n: usize,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        let (results, first_error) = self.collect_results(join_set).await?;
        let clusters = cluster_by_similarity(&results);

        // Find any cluster with >= n members
        if let Some(cluster) = clusters.iter().find(|c| c.len() >= n) {
            let agreement = cluster.len() as f32 / results.len() as f32;
            let best_idx = *cluster
                .iter()
                .max_by(|&&a, &&b| compare_confidence(results[a].confidence, results[b].confidence))
                .unwrap();
            Ok(ConfidentValue::from_consensus(
                results[best_idx].value.clone(),
                agreement,
            ))
        } else {
            Err(RuntimeError::PoolError(format!(
                "pool '{}': quorum of {} not reached{}",
                self.decl.name.node,
                n,
                reason(&first_error)
            )))
        }
    }

    /// Return after the first n workers succeed, pick highest confidence.
    async fn resolve_first(
        &self,
        n: usize,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<ConfidentValue, RuntimeError> {
        let mut results = Vec::new();
        let mut first_error = None;

        while results.len() < n {
            match join_set.join_next().await {
                Some(Ok(Ok(cv))) => results.push(cv),
                Some(Ok(Err(e))) if is_terminal(&e) => return Err(e),
                Some(other) => {
                    if first_error.is_none() {
                        first_error = worker_failure(&other);
                    }
                }
                None => break,
            }
        }

        results
            .into_iter()
            .max_by(|a, b| compare_confidence(a.confidence, b.confidence))
            .ok_or_else(|| {
                RuntimeError::PoolError(format!(
                    "pool '{}': fewer than {} workers succeeded{}",
                    self.decl.name.node,
                    n,
                    reason(&first_error)
                ))
            })
    }

    // ── Helpers ──────────────────────────────────────────────────────────────

    async fn collect_results(
        &self,
        join_set: &mut JoinSet<Result<ConfidentValue, RuntimeError>>,
    ) -> Result<(Vec<ConfidentValue>, Option<String>), RuntimeError> {
        let mut results = Vec::new();
        let mut first_error = None;
        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(Ok(cv)) => results.push(cv),
                Ok(Err(e)) if is_terminal(&e) => return Err(e),
                other => {
                    if first_error.is_none() {
                        first_error = worker_failure(&other);
                    }
                }
            }
        }
        if results.is_empty() {
            return Err(RuntimeError::PoolError(format!(
                "pool '{}': all workers failed{}",
                self.decl.name.node,
                reason(&first_error)
            )));
        }
        Ok((results, first_error))
    }

    async fn try_fallback(
        &self,
        args: &[ConfidentValue],
    ) -> Result<Option<ConfidentValue>, RuntimeError> {
        // Decision 15: a stopped run builds and runs no fallback either.
        if self
            .run_owner
            .as_ref()
            .is_some_and(|owner| owner.is_stopped())
        {
            return Err(self.refused());
        }
        self.check_budget()?;
        let Some(fallback_name) = self.decl.fallback.as_ref() else {
            return Ok(None);
        };
        let executor = self.task_executor();

        // Look up the fallback as a task
        let Some(task) = self.program.items.iter().find_map(|item| match &item.node {
            TopLevel::Task(t) if t.name.node == fallback_name.node => Some(t.clone()),
            _ => None,
        }) else {
            return Ok(None);
        };

        let fallback_result = executor.call_task(&task, args.to_vec()).await;
        if !matches!(
            &fallback_result,
            Err(RuntimeError::BudgetExceeded { .. } | RuntimeError::Exit(_))
        ) {
            self.check_budget()?;
        }
        match fallback_result {
            Ok(val) => Ok(Some(val)),
            Err(e) if is_terminal(&e) => Err(e),
            Err(_) => Ok(None),
        }
    }
}

// ── Similarity clustering ────────────────────────────────────────────────────

/// Group results into clusters where members have Jaccard similarity > 0.5
/// on their text representation.
fn cluster_by_similarity(results: &[ConfidentValue]) -> Vec<Vec<usize>> {
    let texts: Vec<String> = results.iter().map(|r| format!("{}", r.value)).collect();

    let mut clusters: Vec<Vec<usize>> = Vec::new();

    for (i, text) in texts.iter().enumerate() {
        let mut placed = false;
        for cluster in &mut clusters {
            let rep = &texts[cluster[0]];
            if jaccard_similarity(text, rep) > 0.5 {
                cluster.push(i);
                placed = true;
                break;
            }
        }
        if !placed {
            clusters.push(vec![i]);
        }
    }

    clusters
}

// ── Duration conversion ──────────────────────────────────────────────────────

fn ast_duration_to_tokio(d: &Duration) -> tokio::time::Duration {
    let secs = match d.unit {
        DurationUnit::Seconds => d.value,
        DurationUnit::Minutes => d.value * 60,
        DurationUnit::Hours => d.value * 3600,
        DurationUnit::Days => d.value * 86400,
    };
    tokio::time::Duration::from_secs(secs)
}

fn format_duration(d: &Duration) -> String {
    match d.unit {
        DurationUnit::Seconds => format!("{}s", d.value),
        DurationUnit::Minutes => format!("{}m", d.value),
        DurationUnit::Hours => format!("{}h", d.value),
        DurationUnit::Days => format!("{}d", d.value),
    }
}

fn strategy_label(s: &PoolStrategy) -> String {
    match s {
        PoolStrategy::Fastest => "fastest".to_string(),
        PoolStrategy::All => "all".to_string(),
        PoolStrategy::Majority => "majority".to_string(),
        PoolStrategy::Quorum(n) => format!("quorum({})", n),
        PoolStrategy::First(n) => format!("first({})", n),
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::confidence::ConfidentValue;

    #[test]
    fn cluster_identical_texts() {
        let results = vec![
            ConfidentValue::deterministic(Value::Text("yes".to_string())),
            ConfidentValue::deterministic(Value::Text("yes".to_string())),
            ConfidentValue::deterministic(Value::Text("no".to_string())),
        ];
        let clusters = cluster_by_similarity(&results);
        assert_eq!(clusters.len(), 2);
        // First cluster has 2 "yes" results
        assert_eq!(clusters[0].len(), 2);
        assert_eq!(clusters[1].len(), 1);
    }

    #[test]
    fn cluster_similar_texts() {
        let results = vec![
            ConfidentValue::deterministic(Value::Text(
                "the speed of light is about 300000 km/s".to_string(),
            )),
            ConfidentValue::deterministic(Value::Text(
                "the speed of light is approximately 300000 km/s".to_string(),
            )),
            ConfidentValue::deterministic(Value::Text("I don't know the answer".to_string())),
        ];
        let clusters = cluster_by_similarity(&results);
        // First two should cluster together (high word overlap)
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].len(), 2);
    }

    #[test]
    fn cluster_all_different() {
        let results = vec![
            ConfidentValue::deterministic(Value::Text("alpha".to_string())),
            ConfidentValue::deterministic(Value::Text("beta".to_string())),
            ConfidentValue::deterministic(Value::Text("gamma".to_string())),
        ];
        let clusters = cluster_by_similarity(&results);
        assert_eq!(clusters.len(), 3);
    }

    #[test]
    fn duration_conversion() {
        let d = Duration {
            value: 30,
            unit: DurationUnit::Seconds,
        };
        assert_eq!(
            ast_duration_to_tokio(&d),
            tokio::time::Duration::from_secs(30)
        );

        let d = Duration {
            value: 2,
            unit: DurationUnit::Minutes,
        };
        assert_eq!(
            ast_duration_to_tokio(&d),
            tokio::time::Duration::from_secs(120)
        );

        let d = Duration {
            value: 1,
            unit: DurationUnit::Hours,
        };
        assert_eq!(
            ast_duration_to_tokio(&d),
            tokio::time::Duration::from_secs(3600)
        );
    }

    #[test]
    fn strategy_labels() {
        assert_eq!(strategy_label(&PoolStrategy::Fastest), "fastest");
        assert_eq!(strategy_label(&PoolStrategy::All), "all");
        assert_eq!(strategy_label(&PoolStrategy::Majority), "majority");
        assert_eq!(strategy_label(&PoolStrategy::Quorum(3.0)), "quorum(3)");
        assert_eq!(strategy_label(&PoolStrategy::First(2.0)), "first(2)");
    }

    #[tokio::test]
    async fn await_remaining_workers_returns_exit_and_aborts_the_rest() {
        let program = crate::parser::parse(
            r#"task Worker
  needs input: Text
  gives Text
  do
    give "ok"

pool workers
  workers: Worker * 2
  strategy: fastest

fn main
  result = workers.send("run", "x")
  say result
"#,
        )
        .expect("pool program parses");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Pool(pool) => Some(pool.clone()),
                _ => None,
            })
            .expect("pool declaration");
        let mut pool = PoolExecutor::new(
            decl,
            &program,
            Arc::new(ProviderRegistry::new("mock")),
            None,
        )
        .expect("pool executor");
        pool.cost_tracker = Some(CostTracker::new(Some(10.0), 100));

        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        join_set.spawn(async { Err(RuntimeError::Exit(7)) });
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let never = Arc::new(tokio::sync::Notify::new());
        join_set.spawn(async move {
            never.notified().await;
            let _ = done_tx.send(());
            Ok(ConfidentValue::deterministic(Value::Text(
                "late".to_string(),
            )))
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            pool.await_remaining_workers(&mut join_set, None),
        )
        .await
        .expect("an exit from a remaining worker must end the wait");
        assert!(
            matches!(result, Some(RuntimeError::Exit(7))),
            "expected Exit(7), got {result:?}"
        );
        assert!(join_set.is_empty(), "remaining workers must be drained");
        assert!(
            matches!(
                done_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "the blocked worker must be aborted"
        );
    }

    #[tokio::test]
    async fn unknown_confidence_never_wins_a_pool_pick() {
        let pool = unit_pool();
        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        join_set.spawn(async { Ok(ConfidentValue::unknown(Value::Text("unknown".into()))) });
        join_set.spawn(async { Ok(ConfidentValue::from_llm(Value::Text("known".into()), 0.4)) });
        // `fastest` returns early only for `sure`; the known fallback wins.
        let fastest = pool.resolve_fastest(&mut join_set).await.expect("fastest");
        assert_eq!(fastest.confidence, Some(0.4));

        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        join_set.spawn(async { Ok(ConfidentValue::unknown(Value::Text("unknown".into()))) });
        join_set.spawn(async { Ok(ConfidentValue::from_llm(Value::Text("known".into()), 0.9)) });
        let first = pool.resolve_first(2, &mut join_set).await.expect("first");
        assert_eq!(first.confidence, Some(0.9));

        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        join_set.spawn(async { Ok(ConfidentValue::unknown(Value::Text("unknown".into()))) });
        join_set.spawn(async { Ok(ConfidentValue::from_llm(Value::Text("known".into()), 0.9)) });
        let all = pool.resolve_all(&mut join_set).await.expect("all");
        assert_eq!(all.confidence, None);

        // Unknown against a known zero in both completion orders: known wins.
        async fn pick(
            pool: &PoolExecutor,
            fastest: bool,
            first: ConfidentValue,
            second: ConfidentValue,
        ) -> ConfidentValue {
            let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
            let (first_done_tx, first_done_rx) = tokio::sync::oneshot::channel();
            join_set.spawn(async move {
                let _ = first_done_tx.send(());
                Ok(first)
            });
            join_set.spawn(async move {
                let _ = first_done_rx.await;
                Ok(second)
            });
            if fastest {
                pool.resolve_fastest(&mut join_set).await.expect("fastest")
            } else {
                pool.resolve_first(2, &mut join_set).await.expect("first")
            }
        }
        let unknown = || ConfidentValue::unknown(Value::Text("unknown".into()));
        let known_zero = || ConfidentValue::from_llm(Value::Text("known".into()), 0.0);
        for (first, second) in [(unknown(), known_zero()), (known_zero(), unknown())] {
            for fastest in [true, false] {
                let picked = pick(&pool, fastest, first.clone(), second.clone()).await;
                assert_eq!(picked.value.to_string(), "known", "fastest {fastest}");
                assert_eq!(picked.confidence, Some(0.0), "fastest {fastest}");
            }
        }
    }

    fn unit_pool() -> PoolExecutor {
        let program = crate::parser::parse(
            r#"task Worker
  needs input: Text
  gives Text
  do
    give "ok"

pool workers
  workers: Worker * 1
  strategy: fastest
"#,
        )
        .expect("pool program parses");
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.node {
                TopLevel::Pool(pool) => Some(pool.clone()),
                _ => None,
            })
            .expect("pool declaration");
        PoolExecutor::new(
            decl,
            &program,
            Arc::new(ProviderRegistry::new("mock")),
            None,
        )
        .expect("pool executor")
    }

    #[tokio::test]
    async fn fastest_names_a_worker_panic() {
        let pool = unit_pool();
        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        join_set.spawn(async {
            panic!("boom");
        });

        let err = pool
            .resolve_fastest(&mut join_set)
            .await
            .expect_err("a panicking worker must fail the pool");
        let message = err.to_string();
        assert!(
            message.starts_with("pool error: pool 'workers': all workers failed: worker panicked:"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn fastest_ignores_a_cancelled_worker() {
        let pool = unit_pool();
        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        let handle = join_set
            .spawn(async { std::future::pending::<Result<ConfidentValue, RuntimeError>>().await });
        handle.abort();

        let err = pool
            .resolve_fastest(&mut join_set)
            .await
            .expect_err("no result must fail the pool");
        assert_eq!(
            err.to_string(),
            "pool error: pool 'workers': all workers failed"
        );
    }

    #[tokio::test]
    async fn fastest_keeps_the_first_worker_error_by_completion_order() {
        let pool = unit_pool();
        let mut join_set: JoinSet<Result<ConfidentValue, RuntimeError>> = JoinSet::new();
        let (first_done_tx, first_done_rx) = tokio::sync::oneshot::channel();
        join_set.spawn(async move {
            let _ = first_done_tx.send(());
            Err(RuntimeError::FlowError("first".to_string()))
        });
        join_set.spawn(async move {
            let _ = first_done_rx.await;
            Err(RuntimeError::FlowError("second".to_string()))
        });

        let err = pool
            .resolve_fastest(&mut join_set)
            .await
            .expect_err("all failing workers must fail the pool");
        assert!(
            err.to_string().ends_with(": flow error: first"),
            "expected the first completed error, got {err}"
        );
    }
}
