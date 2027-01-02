// FORGE async timer engine — issue #20
// Named countdown timers that live on agents and fire handlers independently.
// Uses tokio tasks for async countdowns with oneshot cancellation.

use std::collections::HashMap;

use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::ast::{DurationUnit, Spanned, TimerField};
use crate::runtime::confidence::ConfidentValue;
use crate::runtime::task_owner::RunOwner;
use crate::tracer::Tracer;

// ── Types ───────────────────────────────────────────────────────────────────

/// A timer expiry event delivered to the agent's main loop.
#[derive(Debug)]
pub struct TimerFired {
    pub timer_name: String,
    pub context: Option<ConfidentValue>,
    pub agent_id: String,
}

/// A single active timer instance (one per `start` call).
/// Multiple instances can exist for the same timer name with different contexts.
struct TimerInstance {
    context: Option<ConfidentValue>,
    cancel_tx: oneshot::Sender<()>,
    abort: AbortHandle,
}

/// Async timer engine that spawns tokio tasks for countdown timers.
pub struct TimerEngine {
    agent_id: String,
    durations: HashMap<String, std::time::Duration>,
    active: HashMap<String, Vec<TimerInstance>>,
    fire_tx: mpsc::Sender<TimerFired>,
    tracer: Option<Tracer>,
    owner: Option<RunOwner>,
}

// ── Duration conversion ─────────────────────────────────────────────────────

fn ast_duration_to_std(dur: &crate::ast::Duration) -> std::time::Duration {
    let secs = match dur.unit {
        DurationUnit::Seconds => dur.value,
        DurationUnit::Minutes => dur.value * 60,
        DurationUnit::Hours => dur.value * 3600,
        DurationUnit::Days => dur.value * 86400,
    };
    std::time::Duration::from_secs(secs)
}

// ── Implementation ──────────────────────────────────────────────────────────

impl TimerEngine {
    /// Create a new timer engine from agent timer declarations.
    pub fn new(
        agent_id: &str,
        timer_fields: &[Spanned<TimerField>],
        fire_tx: mpsc::Sender<TimerFired>,
        tracer: Option<Tracer>,
    ) -> Self {
        let mut durations = HashMap::new();
        for tf in timer_fields {
            durations.insert(
                tf.node.name.node.clone(),
                ast_duration_to_std(&tf.node.duration.node),
            );
        }
        Self {
            agent_id: agent_id.to_string(),
            durations,
            active: HashMap::new(),
            fire_tx,
            tracer,
            owner: None,
        }
    }

    pub fn set_owner(&mut self, owner: RunOwner) {
        self.owner = Some(owner);
    }

    pub fn with_owner(mut self, owner: RunOwner) -> Self {
        self.set_owner(owner);
        self
    }

    /// Start a named timer. Spawns a tokio task that fires after the declared duration.
    pub fn start(&mut self, name: &str, context: Option<ConfidentValue>) -> Result<(), TimerError> {
        let duration = self
            .durations
            .get(name)
            .copied()
            .ok_or_else(|| TimerError::UnknownTimer(name.to_string()))?;

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

        let fire_tx = self.fire_tx.clone();
        let agent_id = self.agent_id.clone();
        let timer_name = name.to_string();
        let ctx_clone = context.clone();

        let task = async move {
            tokio::select! {
                biased;
                _ = cancel_rx => {
                    // Cancelled — do nothing
                }
                _ = tokio::time::sleep(duration) => {
                    let _ = fire_tx.send(TimerFired {
                        timer_name,
                        context: ctx_clone,
                        agent_id,
                    }).await;
                }
            }
        };
        let handle = match self.owner {
            Some(ref owner) => match owner.try_spawn(task) {
                Some(handle) => handle,
                None => return Ok(()),
            },
            None => tokio::spawn(task),
        };

        if let Some(ref tracer) = self.tracer {
            tracer.timer_started(&self.agent_id, name, duration.as_secs());
        }

        let instance = TimerInstance {
            context,
            cancel_tx,
            abort: handle.abort_handle(),
        };
        self.active
            .entry(name.to_string())
            .or_default()
            .push(instance);
        Ok(())
    }

    /// Cancel a named timer. If context is provided, only cancel instances with
    /// matching context. If context is None, cancel all instances of this timer.
    pub fn cancel(
        &mut self,
        name: &str,
        context: &Option<ConfidentValue>,
    ) -> Result<(), TimerError> {
        if !self.durations.contains_key(name) {
            return Err(TimerError::UnknownTimer(name.to_string()));
        }

        let mut cancelled = false;
        if let Some(instances) = self.active.remove(name) {
            match context {
                None => {
                    // Cancel all instances
                    cancelled = !instances.is_empty();
                    for inst in instances {
                        let _ = inst.cancel_tx.send(());
                        inst.abort.abort();
                    }
                }
                Some(ctx) => {
                    let mut remaining = Vec::new();
                    for inst in instances {
                        if context_matches(&inst.context, ctx) {
                            cancelled = true;
                            let _ = inst.cancel_tx.send(());
                            inst.abort.abort();
                        } else {
                            remaining.push(inst);
                        }
                    }
                    if !remaining.is_empty() {
                        self.active.insert(name.to_string(), remaining);
                    }
                }
            }
        }
        if cancelled {
            if let Some(ref tracer) = self.tracer {
                tracer.timer_cancelled(&self.agent_id, name);
            }
        }
        Ok(())
    }

    /// Reset a named timer: cancel existing + start fresh with same duration.
    pub fn reset(&mut self, name: &str, context: Option<ConfidentValue>) -> Result<(), TimerError> {
        self.cancel(name, &context)?;
        self.start(name, context)
    }

    /// Cancel all active timers (for agent shutdown).
    pub fn cancel_all(&mut self) {
        for (_name, instances) in self.active.drain() {
            for inst in instances {
                let _ = inst.cancel_tx.send(());
                inst.abort.abort();
            }
        }
    }
}

impl Drop for TimerEngine {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

/// Compare timer context values for cancel matching.
/// Uses string representation since ConfidentValue doesn't implement PartialEq.
fn context_matches(instance_ctx: &Option<ConfidentValue>, cancel_ctx: &ConfidentValue) -> bool {
    match instance_ctx {
        None => false,
        Some(inst_val) => format!("{}", inst_val.value) == format!("{}", cancel_ctx.value),
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum TimerError {
    UnknownTimer(String),
}

impl std::fmt::Display for TimerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimerError::UnknownTimer(name) => write!(f, "unknown timer: {}", name),
        }
    }
}

impl std::error::Error for TimerError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration as StdDuration, Instant};

    use crate::ast::Span;

    fn timer_field(name: &str, secs: u64) -> Spanned<TimerField> {
        let span = Span { start: 0, end: 0 };
        Spanned::new(
            TimerField {
                name: Spanned::new(name.to_string(), span),
                duration: Spanned::new(
                    crate::ast::Duration {
                        value: secs,
                        unit: DurationUnit::Seconds,
                    },
                    span,
                ),
            },
            span,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_timer_whose_deadline_passed_never_fires() {
        let (fire_tx, mut fire_rx) = mpsc::channel::<TimerFired>(4);
        let mut engine = TimerEngine::new("agent1", &[timer_field("timeout", 5)], fire_tx, None);

        engine.start("timeout", None).unwrap();
        tokio::time::advance(StdDuration::from_secs(5)).await;
        engine.cancel("timeout", &None).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(StdDuration::from_secs(10)).await;
        tokio::task::yield_now().await;

        assert!(fire_rx.try_recv().is_err(), "cancelled timer fired");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_engine_ends_its_tasks() {
        let owner = RunOwner::new();
        let (fire_tx, mut fire_rx) = mpsc::channel::<TimerFired>(4);
        let mut engine = TimerEngine::new("agent1", &[timer_field("timeout", 5)], fire_tx, None)
            .with_owner(owner.clone());

        engine.start("timeout", None).unwrap();
        assert_eq!(owner.running(), 1);

        drop(engine);
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while owner.running() != 0 {
            assert!(Instant::now() < deadline, "timer task did not finish");
            tokio::task::yield_now().await;
        }
        assert_eq!(owner.running(), 0);

        tokio::time::advance(StdDuration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(fire_rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn start_after_owner_stopped_starts_and_cancels_nothing() {
        let owner = RunOwner::new();
        owner.seal();
        let tracer = crate::tracer::Tracer::with_capture();
        let (fire_tx, mut fire_rx) = mpsc::channel::<TimerFired>(4);
        let mut engine = TimerEngine::new(
            "agent1",
            &[timer_field("timeout", 5)],
            fire_tx,
            Some(tracer.clone()),
        )
        .with_owner(owner.clone());

        engine.start("timeout", None).unwrap();
        engine.cancel("timeout", &None).unwrap();
        assert_eq!(owner.running(), 0);
        let events = tracer.captured_events();
        assert!(
            !events.iter().any(|event| event == "timer_started"),
            "unexpected trace events: {events:?}"
        );
        assert!(
            !events.iter().any(|event| event == "timer_cancelled"),
            "unexpected trace events: {events:?}"
        );
        tokio::time::advance(StdDuration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(fire_rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn set_owner_tracks_only_new_timers() {
        let owner = RunOwner::new();
        let (fire_tx, mut fire_rx) = mpsc::channel::<TimerFired>(4);
        let mut engine = TimerEngine::new("agent1", &[timer_field("timeout", 5)], fire_tx, None);

        engine.start("timeout", None).unwrap();
        assert_eq!(owner.running(), 0);

        engine.set_owner(owner.clone());
        assert_eq!(owner.running(), 0);

        engine.start("timeout", None).unwrap();
        assert_eq!(owner.running(), 1);

        drop(engine);
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while owner.running() != 0 {
            assert!(Instant::now() < deadline, "timer task did not finish");
            tokio::task::yield_now().await;
        }
        assert_eq!(owner.running(), 0);
        tokio::time::advance(StdDuration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(fire_rx.try_recv().is_err());
    }
}
