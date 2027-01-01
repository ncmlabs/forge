// FORGE structured execution tracer
// Emits JSON trace events to stderr for accountability (Principle VIII).
// See issue #9.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::llm::{AnswerConfidence, ConfidenceOrigin};
use crate::runtime::cost_aggregator::{CostAggregator, SharedCostAggregator};

type TraceLog = Vec<(String, serde_json::Value)>;

/// Per-instance run statistics for one trace bucket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bucket {
    pub llm_calls: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: f64,
    pub confidences: Vec<f64>,
    pub warden_events: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentBucket {
    pub identity: AgentIdentity,
    pub bucket: Bucket,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunSnapshot {
    pub by_agent: Vec<AgentBucket>,
    pub outside_agent: Bucket,
}

impl RunSnapshot {
    /// Fold every agent bucket in snapshot order, then the unscoped bucket.
    pub fn total(&self) -> Bucket {
        let mut total = Bucket::default();
        for agent in &self.by_agent {
            total.llm_calls += agent.bucket.llm_calls;
            total.tokens_in += agent.bucket.tokens_in;
            total.tokens_out += agent.bucket.tokens_out;
            total.cost_usd += agent.bucket.cost_usd;
            total
                .confidences
                .extend_from_slice(&agent.bucket.confidences);
            total.warden_events += agent.bucket.warden_events;
        }
        total.llm_calls += self.outside_agent.llm_calls;
        total.tokens_in += self.outside_agent.tokens_in;
        total.tokens_out += self.outside_agent.tokens_out;
        total.cost_usd += self.outside_agent.cost_usd;
        total
            .confidences
            .extend_from_slice(&self.outside_agent.confidences);
        total.warden_events += self.outside_agent.warden_events;
        total
    }
}

#[derive(Debug, Default)]
struct RunStatsInner {
    by_instance: HashMap<Uuid, AgentBucket>,
    outside_agent: Bucket,
}

impl RunStatsInner {
    fn bucket_mut(&mut self, identity: Option<&AgentIdentity>) -> &mut Bucket {
        match identity {
            Some(identity) => {
                &mut self
                    .by_instance
                    .entry(identity.instance_id)
                    .or_insert_with(|| AgentBucket {
                        identity: identity.clone(),
                        bucket: Bucket::default(),
                    })
                    .bucket
            }
            None => &mut self.outside_agent,
        }
    }
}

/// In-memory counters behind the end-of-run summary (#479). They are folded
/// from the trace events themselves in [`Tracer::emit`] — there is no second
/// collection path — and every `Tracer` clone shares them, so spawned children
/// and pool workers contribute to the run they belong to.
#[derive(Debug, Default)]
pub struct RunStats {
    inner: Mutex<RunStatsInner>,
}

impl RunStats {
    /// Fold one trace event into the counters: `llm_response` is one LLM call
    /// (its `confidence` feeds the spread), and a warden event is an actual
    /// intervention (`ward_action`).
    fn record(&self, event: &str, data: &serde_json::Value, identity: Option<&AgentIdentity>) {
        // `StateTransition` is identity-stamped for lineage but counts toward
        // no summary metric and must not add a row (#838).
        if event == "StateTransition" {
            return;
        }
        if identity.is_none() && !matches!(event, "llm_response" | "ward_action" | "session_cost") {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let bucket = inner.bucket_mut(identity);
        match event {
            "llm_response" => {
                bucket.llm_calls += 1;
                if let Some(tokens_in) = data.get("tokens_in").and_then(|v| v.as_u64()) {
                    bucket.tokens_in += tokens_in;
                }
                if let Some(tokens_out) = data.get("tokens_out").and_then(|v| v.as_u64()) {
                    bucket.tokens_out += tokens_out;
                }
                if let Some(cost) = data.get("cost_usd").and_then(|v| v.as_f64()) {
                    // Same rule as `CostTracker::record_usage`: a non-finite or
                    // non-positive charge is broken accounting, not spend.
                    if cost.is_finite() && cost > 0.0 {
                        bucket.cost_usd += cost;
                    }
                }
                // Embeddings report no model confidence — their `1.0` is a
                // placeholder, so they count as calls but must not flatter the
                // spread (Principle I: the spread is honest).
                let embedding = matches!(
                    data.get("operation").and_then(|o| o.as_str()),
                    Some("embed" | "search")
                );
                if !embedding {
                    if let Some(confidence) = data.get("confidence").and_then(|c| c.as_f64()) {
                        bucket.confidences.push(confidence);
                    }
                }
            }
            // `supervision_tree` is a snapshot the warden emits at every start
            // (`warded.rs`), not an intervention: counting it made a clean
            // warded run report `1 warden event` (#479 review).
            "ward_action" => {
                bucket.warden_events += 1;
            }
            "session_cost" => {
                if let Some(cost) = data.get("cost_delta_usd").and_then(|v| v.as_f64()) {
                    if cost.is_finite() && cost > 0.0 {
                        bucket.cost_usd += cost;
                    }
                }
            }
            _ => {}
        }
    }

    /// Per-instance counters, sorted by `(agent, attempt, instance_id)`.
    pub fn snapshot(&self) -> RunSnapshot {
        let inner = self.inner.lock().unwrap();
        let mut by_agent: Vec<AgentBucket> = inner.by_instance.values().cloned().collect();
        by_agent.sort_by(|a, b| {
            (
                a.identity.agent.as_str(),
                a.identity.attempt,
                a.identity.instance_id,
            )
                .cmp(&(
                    b.identity.agent.as_str(),
                    b.identity.attempt,
                    b.identity.instance_id,
                ))
        });
        RunSnapshot {
            by_agent,
            outside_agent: inner.outside_agent.clone(),
        }
    }

    pub fn llm_calls(&self) -> u64 {
        self.snapshot().total().llm_calls
    }

    pub fn warden_events(&self) -> u64 {
        self.snapshot().total().warden_events
    }

    /// Confidence of every LLM call seen so far, in snapshot order.
    pub fn confidences(&self) -> Vec<f64> {
        self.snapshot().total().confidences
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentIdentity {
    pub agent: String,
    pub instance_id: Uuid,
    pub attempt: u32,
    pub previous_instance_id: Option<Uuid>,
}

impl AgentIdentity {
    pub fn new(agent: &str) -> Self {
        Self {
            agent: agent.to_string(),
            instance_id: Uuid::new_v4(),
            attempt: 1,
            previous_instance_id: None,
        }
    }

    pub fn replacement_of(prev: &AgentIdentity) -> Self {
        Self {
            agent: prev.agent.clone(),
            instance_id: Uuid::new_v4(),
            attempt: prev.attempt + 1,
            previous_instance_id: Some(prev.instance_id),
        }
    }
}

#[derive(Clone)]
pub struct Tracer {
    start: Instant,
    captured: Option<Arc<Mutex<TraceLog>>>,
    live_tx: Option<broadcast::Sender<String>>,
    /// Server cost totals (#847), recorded directly by [`Tracer::emit`] and
    /// shared with every clone and scoped child, like the live stream.
    cost_aggregator: Option<SharedCostAggregator>,
    /// Run-summary counters, shared with every clone (#479).
    stats: Arc<RunStats>,
    /// Write events to stderr. `false` only for [`Tracer::counting`].
    stderr: bool,
    identity: Option<Arc<AgentIdentity>>,
}

impl Default for Tracer {
    fn default() -> Self {
        Self::new()
    }
}

pub struct LLMResponseInfo<'a> {
    pub operation: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub cost_usd: f32,
    /// Value traces as a number or `null`, with its origin beside it (#814).
    pub confidence: AnswerConfidence,
    pub agent_name: Option<&'a str>,
    pub request_id: &'a str,
    /// Routing phase declared at the call-site (#361). Drives the per-phase
    /// slices in `cost_aggregator`. None for bare `reason`/`classify` calls.
    pub phase: Option<&'a str>,
}

impl Tracer {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            captured: None,
            live_tx: None,
            cost_aggregator: None,
            stats: Arc::new(RunStats::default()),
            stderr: true,
            identity: None,
        }
    }

    /// Create a tracer that captures events in memory (for conformance tests).
    pub fn with_capture() -> Self {
        Self {
            start: Instant::now(),
            captured: Some(Arc::new(Mutex::new(Vec::new()))),
            live_tx: None,
            cost_aggregator: None,
            stats: Arc::new(RunStats::default()),
            stderr: true,
            identity: None,
        }
    }

    /// Create a tracer that broadcasts events to an SSE channel (for live streaming).
    pub fn with_live(tx: broadcast::Sender<String>) -> Self {
        Self {
            start: Instant::now(),
            captured: None,
            live_tx: Some(tx),
            cost_aggregator: Some(Arc::new(Mutex::new(CostAggregator::new()))),
            stats: Arc::new(RunStats::default()),
            stderr: true,
            identity: None,
        }
    }

    /// Create a tracer that only feeds the run-summary counters: no stderr
    /// output, no capture, no live stream. `forge run` / `trace` / `test` always
    /// need the counters; only trace mode wants the events printed (#479).
    pub fn counting() -> Self {
        Self {
            start: Instant::now(),
            captured: None,
            live_tx: None,
            cost_aggregator: None,
            stats: Arc::new(RunStats::default()),
            stderr: false,
            identity: None,
        }
    }

    /// Clone this tracer with an agent identity attached to the listed event
    /// kinds. Capture, live stream, cost totals and statistics are shared with
    /// the parent.
    pub fn scoped(&self, identity: AgentIdentity) -> Tracer {
        let mut tracer = self.clone();
        tracer.identity = Some(Arc::new(identity));
        tracer
    }

    pub fn identity(&self) -> Option<&AgentIdentity> {
        self.identity.as_deref()
    }

    pub fn new_request_id() -> String {
        Uuid::new_v4().to_string()
    }

    /// The run-summary counters this tracer feeds, shared with its clones.
    pub fn stats(&self) -> Arc<RunStats> {
        self.stats.clone()
    }

    /// The server cost totals this tracer records into, shared with its clones.
    pub fn cost_aggregator(&self) -> Option<SharedCostAggregator> {
        self.cost_aggregator.clone()
    }

    /// Return captured event type names in order.
    pub fn captured_events(&self) -> Vec<String> {
        self.captured.as_ref().map_or_else(Vec::new, |buf| {
            buf.lock()
                .unwrap()
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        })
    }

    /// Return captured (name, payload) pairs in order — for tests.
    pub fn captured_log(&self) -> Vec<(String, serde_json::Value)> {
        self.captured
            .as_ref()
            .map_or_else(Vec::new, |buf| buf.lock().unwrap().clone())
    }

    fn ts_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn emit(&self, event: &str, data: serde_json::Value) {
        // Root keys are reserved for the trace kind and timestamp, so a
        // payload field can never overwrite them (#607).
        let mut obj = match data {
            serde_json::Value::Object(map) => serde_json::Value::Object(map),
            _ => serde_json::json!({}),
        };
        let identity = self.identity.as_deref().filter(|_| {
            matches!(
                event,
                "llm_request"
                    | "llm_response"
                    | "AgentStarted"
                    | "HandlerStarted"
                    | "HandlerCompleted"
                    | "StateTransition"
                    | "AgentShutdown"
                    | "agent_state_restored"
                    | "ward_action"
                    | "session_cost"
            )
        });
        if let serde_json::Value::Object(ref mut root) = obj {
            if let Some(identity) = identity {
                root.insert("agent".to_string(), serde_json::json!(identity.agent));
                root.insert(
                    "instance_id".to_string(),
                    serde_json::json!(identity.instance_id.to_string()),
                );
                root.insert("attempt".to_string(), serde_json::json!(identity.attempt));
                if let Some(previous) = identity.previous_instance_id {
                    root.insert(
                        "previous_instance_id".to_string(),
                        serde_json::json!(previous.to_string()),
                    );
                }
            }
        }
        self.stats.record(event, &obj, identity);
        if matches!(
            event,
            "llm_response" | "schedule_skipped_budget" | "schedule_skipped_concurrent"
        ) {
            if let Some(ref cost_aggregator) = self.cost_aggregator {
                let mut aggregator = cost_aggregator.lock().unwrap_or_else(|e| e.into_inner());
                match event {
                    "llm_response" => aggregator.record_llm_event(&obj),
                    "schedule_skipped_budget" => aggregator.record_budget_skip(&obj),
                    "schedule_skipped_concurrent" => aggregator.record_concurrent_skip(&obj),
                    _ => {}
                }
            }
        }
        if let serde_json::Value::Object(ref mut root) = obj {
            root.insert("ts_ms".to_string(), serde_json::json!(self.ts_ms()));
            root.insert("event".to_string(), serde_json::json!(event));
        }
        if let Some(ref buf) = self.captured {
            buf.lock().unwrap().push((event.to_string(), obj.clone()));
        }
        if let Some(ref tx) = self.live_tx {
            let _ = tx.send(obj.to_string());
        }
        if self.stderr {
            eprintln!("{}", obj);
        }
    }

    pub fn llm_request(&self, request_id: &str, operation: &str, prompt: &str) {
        self.emit(
            "llm_request",
            serde_json::json!({
                "request_id": request_id,
                "operation": operation,
                "prompt_len": prompt.len(),
            }),
        );
    }

    pub fn llm_response(&self, info: &LLMResponseInfo) {
        let mut data = serde_json::json!({
            "request_id": info.request_id,
            "operation": info.operation,
            "provider": info.provider,
            "model": info.model,
            "tokens_in": info.tokens_in,
            "tokens_out": info.tokens_out,
            "cost_usd": info.cost_usd,
            "confidence": info.confidence.value,
        });
        // Embeddings and search are not token probabilities: no origin.
        if !matches!(info.operation, "embed" | "search") {
            data["confidence_origin"] = serde_json::json!(info.confidence.origin.name());
            if let ConfidenceOrigin::Unknown { reason } = &info.confidence.origin {
                data["confidence_reason"] = serde_json::json!(reason);
            }
        }
        if let Some(agent) = info.agent_name {
            data["agent"] = serde_json::json!(agent);
        }
        if let Some(phase) = info.phase {
            data["phase"] = serde_json::json!(phase);
        }
        self.emit("llm_response", data);
    }

    pub fn when_dispatch(&self, subject: &str, level: &str, matched: bool) {
        self.emit(
            "when_dispatch",
            serde_json::json!({
                "subject": subject,
                "level": level,
                "matched": matched,
            }),
        );
    }

    pub fn task_call(&self, name: &str) {
        self.emit(
            "task_call",
            serde_json::json!({
                "task": name,
            }),
        );
    }

    pub fn task_return(&self, name: &str, success: bool) {
        self.emit(
            "task_return",
            serde_json::json!({
                "task": name,
                "success": success,
            }),
        );
    }

    /// A task body failed and its `if fails` block handled the failure. The
    /// frame carries the failure text and names the handler; secrets are
    /// treated as in other error text (provider keys are redacted at source).
    pub fn task_return_handled(&self, name: &str, error: &str) {
        self.emit(
            "task_return",
            serde_json::json!({
                "task": name,
                "success": true,
                "error": error,
                "handled_by": "if_fails",
            }),
        );
    }

    // ── Say tracing (issue #138) ──────────────────────────────────────────────

    pub fn say(&self, text: &str) {
        self.emit("say", serde_json::json!({ "text": text }));
    }

    // ── Flow / wave / stage tracing ──────────────────────────────────────────

    pub fn flow_start(&self, name: &str, wave_count: usize) {
        self.emit(
            "flow_start",
            serde_json::json!({
                "flow": name,
                "waves": wave_count,
            }),
        );
    }

    pub fn flow_complete(&self, name: &str) {
        self.emit(
            "flow_complete",
            serde_json::json!({
                "flow": name,
            }),
        );
    }

    pub fn wave_start(&self, wave_idx: usize, stages: &[String]) {
        self.emit(
            "wave_start",
            serde_json::json!({
                "wave": wave_idx,
                "stages": stages,
            }),
        );
    }

    pub fn wave_complete(&self, wave_idx: usize) {
        self.emit(
            "wave_complete",
            serde_json::json!({
                "wave": wave_idx,
            }),
        );
    }

    pub fn stage_start(&self, name: &str) {
        self.emit(
            "stage_start",
            serde_json::json!({
                "stage": name,
            }),
        );
    }

    pub fn stage_complete(&self, name: &str, has_give: bool) {
        self.emit(
            "stage_complete",
            serde_json::json!({
                "stage": name,
                "has_give": has_give,
            }),
        );
    }

    // ── Pool tracing ────────────────────────────────────────────────────────

    pub fn pool_send(&self, pool_name: &str, event: &str, worker_count: usize, strategy: &str) {
        self.emit(
            "pool_send",
            serde_json::json!({
                "pool": pool_name,
                "event_name": event,
                "workers": worker_count,
                "strategy": strategy,
            }),
        );
    }

    pub fn pool_resolved(
        &self,
        pool_name: &str,
        strategy: &str,
        success: bool,
        agreement: Option<f32>,
    ) {
        self.emit(
            "pool_resolved",
            serde_json::json!({
                "pool": pool_name,
                "strategy": strategy,
                "success": success,
                "agreement": agreement,
            }),
        );
    }

    // ── Event bus tracing (issue #19) ───────────────────────────────────────

    pub fn event_emit(&self, source_agent: &str, event_name: &str, subscriber_count: usize) {
        self.emit(
            "event_emit",
            serde_json::json!({
                "source_agent": source_agent,
                "event_name": event_name,
                "subscribers": subscriber_count,
            }),
        );
    }

    pub fn event_delivered(&self, event_name: &str, target_agent: &str) {
        self.emit(
            "event_delivered",
            serde_json::json!({
                "event_name": event_name,
                "target_agent": target_agent,
            }),
        );
    }

    pub fn event_delivery_failed(&self, event_name: &str, target_agent: &str, reason: &str) {
        self.emit(
            "event_delivery_failed",
            serde_json::json!({
                "event_name": event_name,
                "target_agent": target_agent,
                "reason": reason,
            }),
        );
    }

    // ── Timer tracing (issue #20) ──────────────────────────────────────────

    pub fn timer_started(&self, agent: &str, timer_name: &str, duration_secs: u64) {
        self.emit(
            "timer_started",
            serde_json::json!({
                "agent": agent,
                "timer": timer_name,
                "duration_secs": duration_secs,
            }),
        );
    }

    pub fn timer_cancelled(&self, agent: &str, timer_name: &str) {
        self.emit(
            "timer_cancelled",
            serde_json::json!({
                "agent": agent,
                "timer": timer_name,
            }),
        );
    }

    pub fn timer_fired(&self, agent: &str, timer_name: &str) {
        self.emit(
            "timer_fired",
            serde_json::json!({
                "agent": agent,
                "timer": timer_name,
            }),
        );
    }

    // ── Schedule tracing (issue #332) ───────────────────────────────────────
    //
    // Schedules are the WakeService-owned counterpart to timers. Each fire,
    // skip, error, and claim contention emits a discrete event so the observer
    // (and replay harness) can reconstruct the cadence deterministically
    // — per Principle II, wall-clock is an oracle on the determinism boundary.

    pub fn schedule_fired(
        &self,
        agent: &str,
        schedule: &str,
        mode: &str,
        scheduled_at_ms: u64,
        wall_time_ms: u64,
    ) {
        self.emit(
            "schedule_fired",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "mode": mode,
                "scheduled_at_ms": scheduled_at_ms,
                "wall_time_ms": wall_time_ms,
            }),
        );
    }

    pub fn schedule_skipped_concurrent(&self, agent: &str, schedule: &str, held_by: &str) {
        self.emit(
            "schedule_skipped_concurrent",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "held_by": held_by,
            }),
        );
    }

    pub fn schedule_skipped_budget(&self, agent: &str, schedule: &str, budget_state: &str) {
        self.emit(
            "schedule_skipped_budget",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "budget_state": budget_state,
            }),
        );
    }

    /// The run budget latch tripped (#602). Emitted once when the tracker first
    /// becomes exhausted, with the spend that reached or crossed the limit.
    pub fn budget_exceeded(&self, spent: f32, limit: f32) {
        self.emit(
            "budget_exceeded",
            serde_json::json!({
                "spent": spent,
                "limit": limit,
            }),
        );
    }

    pub fn schedule_errored(&self, agent: &str, schedule: &str, error: &str, retry_count: u32) {
        self.emit(
            "schedule_errored",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "error": error,
                "retry_count": retry_count,
            }),
        );
    }

    pub fn schedule_claim_lost(&self, agent: &str, schedule: &str, winner: &str) {
        self.emit(
            "schedule_claim_lost",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "winner": winner,
            }),
        );
    }

    // ── Wake-mode session rehydration (issue #333) ──────────────────────────
    //
    // `mode: wake` schedules must restore `memory persistent` and re-subscribe
    // the agent to the bus before publishing the wake event. These events make
    // the `fired → rehydrated → published` ordering observable and replayable
    // (Principle I, honesty — handlers never see empty state).

    pub fn schedule_rehydrated(
        &self,
        agent: &str,
        schedule: &str,
        memory_keys_restored: &[String],
    ) {
        self.emit(
            "schedule_rehydrated",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "memory_keys_restored": memory_keys_restored,
            }),
        );
    }

    pub fn session_rehydrate_failed(&self, agent: &str, schedule: &str, error: &str) {
        self.emit(
            "session_rehydrate_failed",
            serde_json::json!({
                "agent": agent,
                "schedule": schedule,
                "error": error,
            }),
        );
    }

    // ── Correlation tracing (issue #334) ────────────────────────────────────
    //
    // Correlations bridge inbound external events to the specialist session
    // that owns the underlying thread/task. Every lookup and every persisted
    // write emits a discrete event so the observer (and replay harness) can
    // reconstruct routing deterministically (Principle I: no silent routing,
    // Principle VII: accountability for which session claimed which key).

    pub fn correlation_hit(&self, event: &str, field: &str, value: &str, target_alias: &str) {
        self.emit(
            "correlation_hit",
            serde_json::json!({
                "event_name": event,
                "field": field,
                "value": value,
                "target_alias": target_alias,
            }),
        );
    }

    pub fn correlation_miss(&self, event: &str, field: &str, value: &str) {
        self.emit(
            "correlation_miss",
            serde_json::json!({
                "event_name": event,
                "field": field,
                "value": value,
            }),
        );
    }

    pub fn correlation_registered(
        &self,
        agent: &str,
        field: &str,
        value: &str,
        target_alias: &str,
    ) {
        self.emit(
            "correlation_registered",
            serde_json::json!({
                "agent": agent,
                "field": field,
                "value": value,
                "target_alias": target_alias,
            }),
        );
    }

    // ── Webhook tracing (issue #336) ────────────────────────────────────────
    //
    // `webhook_received` completes the wake-family surface: schedules (#332),
    // session rehydration (#333), correlations (#334), and external webhook
    // intake. `signature_valid` is `Some(true/false)` when an HMAC secret is
    // configured for the endpoint, `None` when no secret check is required.
    // Principle I: every inbound external trigger is observable.

    pub fn webhook_received(
        &self,
        endpoint: &str,
        signature_valid: Option<bool>,
        body_bytes: usize,
    ) {
        self.emit(
            "webhook_received",
            serde_json::json!({
                "endpoint": endpoint,
                "signature_valid": signature_valid,
                "body_bytes": body_bytes,
            }),
        );
    }

    // ── HTTP server tracing (issue #43) ─────────────────────────────────────

    pub fn http_request(&self, endpoint: &str, method: &str, path: &str) {
        self.emit(
            "http_request",
            serde_json::json!({
                "endpoint": endpoint,
                "method": method,
                "path": path,
            }),
        );
    }

    pub fn http_response(&self, endpoint: &str, status: u16, duration_ms: u64) {
        self.emit(
            "http_response",
            serde_json::json!({
                "endpoint": endpoint,
                "status": status,
                "duration_ms": duration_ms,
            }),
        );
    }

    // ── Exec tracing (issue #40) ──────────────────────────────────────────

    pub fn exec_call(&self, command: &str) {
        self.emit(
            "exec_call",
            serde_json::json!({
                "command": command,
            }),
        );
    }

    pub fn exec_return(&self, command: &str, success: bool, duration_ms: u64) {
        self.emit(
            "exec_return",
            serde_json::json!({
                "command": command,
                "success": success,
                "duration_ms": duration_ms,
            }),
        );
    }

    // ── Command tracing (issue #161) ────────────────────────────────────────

    pub fn command_call(&self, command: &str) {
        self.emit(
            "command_call",
            serde_json::json!({
                "command": command,
            }),
        );
    }

    pub fn command_return(&self, command: &str, success: bool, duration_ms: u64) {
        self.emit(
            "command_return",
            serde_json::json!({
                "command": command,
                "success": success,
                "duration_ms": duration_ms,
            }),
        );
    }

    pub fn command_bg_spawn(&self, command: &str, handle: &str) {
        self.emit(
            "command_bg_spawn",
            serde_json::json!({
                "command": command,
                "handle": handle,
            }),
        );
    }

    pub fn command_bg_complete(&self, handle: &str, success: bool, duration_ms: u64) {
        self.emit(
            "command_bg_complete",
            serde_json::json!({
                "handle": handle,
                "success": success,
                "duration_ms": duration_ms,
            }),
        );
    }

    // ── Session tracing (issue #190) ───────────────────────────────────────

    pub fn session_spawned(&self, session_id: &str) {
        self.emit(
            "session_spawned",
            serde_json::json!({
                "session_id": session_id,
            }),
        );
    }

    pub fn session_state_changed(&self, session_id: &str, status: &str) {
        self.emit(
            "session_state_changed",
            serde_json::json!({
                "session_id": session_id,
                "status": status,
            }),
        );
    }

    pub fn session_progress(&self, session_id: &str, total_cost_usd: f32) {
        self.emit(
            "session_progress",
            serde_json::json!({
                "session_id": session_id,
                "total_cost_usd": total_cost_usd,
            }),
        );
    }

    pub fn session_budget_updated(&self, session_id: &str, total_cost_usd: f32) {
        self.emit(
            "session_budget_updated",
            serde_json::json!({
                "session_id": session_id,
                "total_cost_usd": total_cost_usd,
            }),
        );
    }

    pub fn session_completed(&self, session_id: &str, total_cost_usd: f32) {
        self.emit(
            "session_completed",
            serde_json::json!({
                "session_id": session_id,
                "total_cost_usd": total_cost_usd,
            }),
        );
    }

    pub fn session_failed(&self, session_id: &str, error: &str) {
        self.emit(
            "session_failed",
            serde_json::json!({
                "session_id": session_id,
                "error": error,
            }),
        );
    }

    pub fn session_cancelled(&self, session_id: &str) {
        self.emit(
            "session_cancelled",
            serde_json::json!({
                "session_id": session_id,
            }),
        );
    }

    pub fn session_resume_attempted(&self, session_id: &str) {
        self.emit(
            "session_resume_attempted",
            serde_json::json!({
                "session_id": session_id,
            }),
        );
    }

    pub fn session_resume_failed(&self, session_id: &str, error: &str) {
        self.emit(
            "session_resume_failed",
            serde_json::json!({
                "session_id": session_id,
                "error": error,
            }),
        );
    }

    /// A positive, finite increase in the session's reported cost (#617).
    /// Counted in the run summary under the owning agent (or `outside_agent`)
    /// as cost only: no LLM call, tokens, or confidence.
    pub fn session_cost(&self, session_id: &str, cost_delta_usd: f32) {
        self.emit(
            "session_cost",
            serde_json::json!({
                "session_id": session_id,
                "cost_delta_usd": cost_delta_usd,
            }),
        );
    }

    // ── Skill tracing (issue #40) ──────────────────────────────────────────

    pub fn skill_call(&self, skill_name: &str) {
        self.emit(
            "skill_call",
            serde_json::json!({
                "skill": skill_name,
            }),
        );
    }

    pub fn skill_return(&self, skill_name: &str, success: bool, duration_ms: u64) {
        self.emit(
            "skill_return",
            serde_json::json!({
                "skill": skill_name,
                "success": success,
                "duration_ms": duration_ms,
            }),
        );
    }

    pub fn supervision_tree(&self, warden: &str, active: &[&str], degraded: &[&str]) {
        self.emit(
            "supervision_tree",
            serde_json::json!({
                "warden": warden,
                "active_agents": active,
                "degraded_agents": degraded,
            }),
        );
    }

    pub fn ward_action(
        &self,
        warden: &str,
        agent: &str,
        failure_type: &str,
        response: &str,
        scope: &str,
        retry_count: u64,
    ) {
        self.emit(
            "ward_action",
            serde_json::json!({
                "warden": warden,
                "agent": agent,
                "failure_type": failure_type,
                "response": response,
                "scope": scope,
                "retry_count": retry_count,
            }),
        );
    }

    /// A wrapped signal was dropped because the instance that sent it is no
    /// longer the instance managed under its name (#679): the action it asked
    /// for would have applied to a replacement's failure, or to nobody. The
    /// signal names no agent or kind only when it has no subject at all
    /// (shutdown, a nested wrapper).
    pub fn stale_signal_dropped(
        &self,
        warden: &str,
        agent: Option<&str>,
        signal: Option<&str>,
        origin: Uuid,
        current_instance_id: Option<Uuid>,
    ) {
        self.emit(
            "stale_signal_dropped",
            serde_json::json!({
                "warden": warden,
                "agent": agent,
                "signal": signal,
                "origin": origin.to_string(),
                "current_instance_id": current_instance_id.map(|id| id.to_string()),
            }),
        );
    }

    // ── Agent lifecycle tracing (issue #255) ───────────────────────────────

    /// Restored agent memory and/or lifecycle state from storage (#601).
    pub fn agent_state_restored(
        &self,
        agent: &str,
        memory_keys: &[String],
        lifecycle_state: Option<&str>,
    ) {
        self.emit(
            "agent_state_restored",
            serde_json::json!({
                "agent": agent,
                "memory_keys_restored": memory_keys,
                "lifecycle_state": lifecycle_state,
            }),
        );
    }

    /// A storage read/write for agent state failed and surfaced as a runtime
    /// error naming the key (#601).
    pub fn storage_error(&self, agent: &str, key: &str, error: &str) {
        self.emit(
            "storage_error",
            serde_json::json!({
                "agent": agent,
                "key": key,
                "error": error,
            }),
        );
    }

    pub fn agent_started(&self, agent: &str, pid: u32) {
        self.emit(
            "AgentStarted",
            serde_json::json!({
                "agent": agent,
                "pid": pid,
            }),
        );
    }

    pub fn handler_started(&self, agent: &str, handler: &str) {
        self.emit(
            "HandlerStarted",
            serde_json::json!({
                "agent": agent,
                "handler": handler,
            }),
        );
    }

    pub fn handler_completed(
        &self,
        agent: &str,
        handler: &str,
        status: &str,
        duration_ms: u64,
        confidence: Option<f32>,
    ) {
        self.emit(
            "HandlerCompleted",
            serde_json::json!({
                "agent": agent,
                "handler": handler,
                "status": status,
                "duration_ms": duration_ms,
                "confidence": confidence,
            }),
        );
    }

    /// One `transition to` statement, after the state changed or the
    /// transition was refused; a refusal also carries its `reason`. The
    /// payload never includes memory values, condition text or error text
    /// (#838).
    pub fn state_transition(
        &self,
        agent: &str,
        from: &str,
        to: &str,
        outcome: &str,
        reason: Option<&str>,
    ) {
        let mut data = serde_json::json!({
            "agent": agent,
            "from": from,
            "to": to,
            "outcome": outcome,
        });
        if let Some(reason) = reason {
            data["reason"] = serde_json::json!(reason);
        }
        self.emit("StateTransition", data);
    }

    pub fn agent_shutdown(&self, agent: &str, reason: &str) {
        self.emit(
            "AgentShutdown",
            serde_json::json!({
                "agent": agent,
                "reason": reason,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(confidence: f32) -> LLMResponseInfo<'static> {
        LLMResponseInfo {
            request_id: "test-request",
            operation: "reason",
            provider: "mock",
            model: "mock-model",
            tokens_in: 10,
            tokens_out: 4,
            cost_usd: 0.0001,
            confidence: AnswerConfidence::measured(confidence),
            agent_name: None,
            phase: None,
        }
    }

    fn response_with_cost(
        cost_usd: f32,
        tokens_in: u32,
        tokens_out: u32,
        confidence: f32,
    ) -> LLMResponseInfo<'static> {
        LLMResponseInfo {
            tokens_in,
            tokens_out,
            cost_usd,
            ..response(confidence)
        }
    }

    fn bucket_for<'a>(snapshot: &'a RunSnapshot, identity: &AgentIdentity) -> &'a Bucket {
        snapshot
            .by_agent
            .iter()
            .find(|agent| agent.identity.instance_id == identity.instance_id)
            .map(|agent| &agent.bucket)
            .expect("agent bucket present")
    }

    #[test]
    fn run_stats_fold_trace_events() {
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        tracer.llm_request("req-1", "reason", "why");
        tracer.llm_response(&response(0.8));
        tracer.llm_response(&response(0.4));
        tracer.ward_action("guard", "worker", "timeout", "restart", "agent", 1);
        tracer.ward_action("guard", "worker", "timeout", "restart", "agent", 2);
        // A supervision snapshot is not an intervention, and neither event is
        // an LLM call.
        tracer.supervision_tree("guard", &["worker"], &[]);
        tracer.say("hello");

        assert_eq!(stats.llm_calls(), 2);
        assert_eq!(
            stats.warden_events(),
            2,
            "only ward_action counts as a warden event"
        );
        let confidences = stats.confidences();
        assert_eq!(confidences.len(), 2);
        assert!((confidences[0] - 0.8).abs() < 1e-6, "{confidences:?}");
        assert!((confidences[1] - 0.4).abs() < 1e-6, "{confidences:?}");
    }

    #[test]
    fn unknown_confidence_traces_null_and_leaves_the_spread() {
        let tracer = Tracer::with_capture();
        let stats = tracer.stats();
        tracer.llm_response(&LLMResponseInfo {
            confidence: AnswerConfidence::unknown("test reason"),
            ..response(0.9)
        });
        tracer.llm_response(&response(0.4));
        let log = tracer.captured_log();
        assert_eq!(log[0].1["confidence"], serde_json::Value::Null);
        assert_eq!(log[0].1["confidence_origin"], "unknown");
        assert!(log[0].1.get("origin").is_none());
        // The call counts, the unknown confidence does not join the spread.
        assert_eq!(stats.llm_calls(), 2);
        let confidences = stats.confidences();
        assert_eq!(confidences.len(), 1);
        assert!((confidences[0] - 0.4).abs() < 1e-6, "{confidences:?}");
    }

    #[test]
    fn embedding_calls_count_but_do_not_join_the_confidence_spread() {
        let tracer = Tracer::with_capture();
        let stats = tracer.stats();
        tracer.llm_response(&LLMResponseInfo {
            operation: "embed",
            confidence: AnswerConfidence::measured(1.0),
            ..response(1.0)
        });
        assert_eq!(stats.llm_calls(), 1);
        assert!(stats.confidences().is_empty(), "1.0 is a placeholder");
        assert!(
            tracer.captured_log()[0]
                .1
                .get("confidence_origin")
                .is_none(),
            "embed is not token probabilities: no origin"
        );
    }

    #[test]
    fn tracer_clones_share_run_stats() {
        // This is what makes spawned children and pool workers contribute to
        // the run they belong to: their tracers are clones of the parent's.
        let tracer = Tracer::counting();
        let child = tracer.clone();
        child.llm_response(&response(0.5));
        assert_eq!(tracer.stats().llm_calls(), 1);
        assert_eq!(tracer.stats().confidences().len(), 1);
    }

    #[test]
    fn payload_event_does_not_overwrite_the_trace_kind() {
        let tracer = Tracer::with_capture();
        tracer.event_delivery_failed("Item", "worker", "channel full");
        tracer.emit(
            "custom_event",
            serde_json::json!({ "event": "spoofed", "ts_ms": "spoofed" }),
        );

        let log = tracer.captured_log();
        let failure = &log[0].1;
        assert_eq!(failure["event"], "event_delivery_failed");
        assert_eq!(failure["event_name"], "Item");

        let custom = &log[1].1;
        assert_eq!(custom["event"], "custom_event");
        assert!(custom["ts_ms"].is_u64());
    }

    #[test]
    fn scoped_tracers_keep_identity_separate_and_share_sinks() {
        let parent = Tracer::with_capture();
        let alpha = parent.scoped(AgentIdentity::new("alpha"));
        let beta = parent.scoped(AgentIdentity::new("beta"));
        let alpha_id = alpha.identity().unwrap().clone();
        let beta_id = beta.identity().unwrap().clone();

        alpha.llm_response(&response(0.8));
        beta.llm_response(&response(0.6));
        parent.llm_response(&response(0.4));

        let log = parent.captured_log();
        assert_eq!(log.len(), 3);
        assert_eq!(log[0].1["agent"], "alpha");
        assert_eq!(log[0].1["instance_id"], alpha_id.instance_id.to_string());
        assert_eq!(log[0].1["attempt"], 1);
        assert_eq!(log[1].1["agent"], "beta");
        assert_eq!(log[1].1["instance_id"], beta_id.instance_id.to_string());
        assert_eq!(log[1].1["attempt"], 1);
        assert!(log[2].1.get("agent").is_none());
        assert!(log[2].1.get("instance_id").is_none());
        assert!(log[2].1.get("attempt").is_none());

        assert!(Arc::ptr_eq(&parent.stats(), &alpha.stats()));
        assert!(Arc::ptr_eq(&parent.stats(), &beta.stats()));
        assert_eq!(parent.stats().llm_calls(), 3);
    }

    #[test]
    fn replacement_carries_previous_instance_id_only_when_present() {
        let first = AgentIdentity::new("worker");
        let replacement = AgentIdentity::replacement_of(&first);
        assert_eq!(replacement.agent, first.agent);
        assert_eq!(replacement.attempt, 2);
        assert_eq!(replacement.previous_instance_id, Some(first.instance_id));
        assert_ne!(replacement.instance_id, first.instance_id);

        let tracer = Tracer::with_capture();
        let first_tracer = tracer.scoped(first.clone());
        let replacement_tracer = tracer.scoped(replacement.clone());
        first_tracer.llm_response(&response(0.7));
        replacement_tracer.llm_response(&response(0.7));

        let log = tracer.captured_log();
        assert!(log[0].1.get("previous_instance_id").is_none());
        assert_eq!(
            log[1].1["previous_instance_id"],
            first.instance_id.to_string()
        );
        assert_eq!(log[1].1["instance_id"], replacement.instance_id.to_string());
        assert_eq!(log[1].1["attempt"], 2);
    }

    #[test]
    fn llm_request_and_response_share_request_id_without_prompt_text() {
        let tracer = Tracer::with_capture();
        let prompt = "secret prompt text";
        let request_id = Tracer::new_request_id();
        tracer.llm_request(&request_id, "reason", prompt);
        tracer.llm_response(&LLMResponseInfo {
            request_id: &request_id,
            ..response(0.9)
        });

        let log = tracer.captured_log();
        assert_eq!(log[0].1["request_id"], request_id);
        assert_eq!(log[0].1["prompt_len"], prompt.len());
        assert_eq!(log[1].1["request_id"], request_id);
        for (_, frame) in &log {
            assert!(!frame.to_string().contains(prompt));
        }
    }

    #[test]
    fn non_listed_event_from_scoped_tracer_has_no_identity_fields() {
        let tracer = Tracer::with_capture().scoped(AgentIdentity::new("alpha"));
        tracer.say("hello");
        let frame = &tracer.captured_log()[0].1;
        assert!(frame.get("agent").is_none());
        assert!(frame.get("instance_id").is_none());
        assert!(frame.get("attempt").is_none());
        assert!(frame.get("previous_instance_id").is_none());
    }

    #[test]
    fn state_transition_event_is_identity_stamped_and_leaves_run_stats_unchanged() {
        let tracer = Tracer::with_capture();
        let identity = AgentIdentity::new("worker");
        let scoped = tracer.scoped(identity.clone());
        let before = scoped.stats().snapshot();

        scoped.state_transition("worker", "idle", "busy", "changed", None);
        scoped.state_transition("worker", "busy", "done", "refused", Some("condition_false"));

        assert_eq!(
            scoped.stats().snapshot(),
            before,
            "StateTransition must not change the run summary"
        );
        let log = tracer.captured_log();
        let changed = &log[0].1;
        assert_eq!(changed["event"], "StateTransition");
        assert_eq!(changed["agent"], "worker");
        assert_eq!(changed["instance_id"], identity.instance_id.to_string());
        assert_eq!(changed["attempt"], 1);
        assert!(changed.get("previous_instance_id").is_none());
        assert_eq!(changed["from"], "idle");
        assert_eq!(changed["to"], "busy");
        assert_eq!(changed["outcome"], "changed");
        assert!(
            changed.get("reason").is_none(),
            "changed has no reason: {changed}"
        );
        let refused = &log[1].1;
        assert_eq!(refused["outcome"], "refused");
        assert_eq!(refused["reason"], "condition_false");
    }

    #[test]
    fn snapshot_tracks_interleaved_identities_and_folds_total_in_order() {
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        let mut alpha_a = AgentIdentity::new("alpha");
        alpha_a.instance_id = Uuid::from_u128(1);
        let mut alpha_b = AgentIdentity::new("alpha");
        alpha_b.instance_id = Uuid::from_u128(2);
        let beta = AgentIdentity::new("beta");
        let alpha_a_tracer = tracer.scoped(alpha_a.clone());
        let alpha_b_tracer = tracer.scoped(alpha_b.clone());
        let beta_tracer = tracer.scoped(beta.clone());

        alpha_a_tracer.llm_response(&response_with_cost(0.25, 10, 4, 0.8));
        beta_tracer.llm_response(&response_with_cost(0.5, 20, 5, 0.6));
        tracer.llm_response(&response_with_cost(0.75, 40, 7, 0.4));
        alpha_b_tracer.llm_response(&response_with_cost(0.125, 30, 6, 0.7));
        alpha_a_tracer.llm_response(&response_with_cost(0.125, 11, 3, 0.9));
        beta_tracer.llm_response(&response_with_cost(1.0, 21, 8, 0.5));
        tracer.llm_response(&response_with_cost(0.25, 41, 9, 0.3));
        alpha_b_tracer.llm_response(&response_with_cost(0.0625, 31, 10, 0.2));

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.by_agent.len(), 3);
        assert_eq!(snapshot.by_agent[0].identity.agent, "alpha");
        assert_eq!(snapshot.by_agent[1].identity.agent, "alpha");
        assert_eq!(snapshot.by_agent[2].identity.agent, "beta");
        assert!(
            snapshot.by_agent[0].identity.instance_id < snapshot.by_agent[1].identity.instance_id
        );

        let a = bucket_for(&snapshot, &alpha_a);
        assert_eq!(a.llm_calls, 2);
        assert_eq!(a.tokens_in, 21);
        assert_eq!(a.tokens_out, 7);
        assert_eq!(a.cost_usd, 0.25_f32 as f64 + 0.125_f32 as f64);

        let b = bucket_for(&snapshot, &alpha_b);
        assert_eq!(b.llm_calls, 2);
        assert_eq!(b.tokens_in, 61);
        assert_eq!(b.tokens_out, 16);
        assert_eq!(b.cost_usd, 0.125_f32 as f64 + 0.0625_f32 as f64);

        let beta_bucket = bucket_for(&snapshot, &beta);
        assert_eq!(beta_bucket.llm_calls, 2);
        assert_eq!(beta_bucket.tokens_in, 41);
        assert_eq!(beta_bucket.tokens_out, 13);
        assert_eq!(beta_bucket.cost_usd, 0.5_f32 as f64 + 1.0_f32 as f64);

        assert_eq!(snapshot.outside_agent.llm_calls, 2);
        assert_eq!(snapshot.outside_agent.tokens_in, 81);
        assert_eq!(snapshot.outside_agent.tokens_out, 16);
        assert_eq!(
            snapshot.outside_agent.cost_usd,
            0.75_f32 as f64 + 0.25_f32 as f64
        );

        let expected = Bucket {
            llm_calls: 8,
            tokens_in: 204,
            tokens_out: 52,
            cost_usd: 0.25_f32 as f64
                + 0.125_f32 as f64
                + 0.125_f32 as f64
                + 0.0625_f32 as f64
                + 0.5_f32 as f64
                + 1.0_f32 as f64
                + 0.75_f32 as f64
                + 0.25_f32 as f64,
            // Confidences are f32 values widened to f64 in snapshot order.
            confidences: vec![
                0.800000011920929,
                0.8999999761581421,
                0.699999988079071,
                0.20000000298023224,
                0.6000000238418579,
                0.5,
                0.4000000059604645,
                0.30000001192092896,
            ],
            warden_events: 0,
        };

        assert_eq!(snapshot.total(), expected);
        assert_eq!(snapshot.total().llm_calls, stats.llm_calls());
        assert_eq!(snapshot.total().confidences.len(), 8);
    }

    #[test]
    fn tiny_charges_fold_exactly() {
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        let first = AgentIdentity::new("first");
        let second = AgentIdentity::new("second");
        let first_tracer = tracer.scoped(first.clone());
        let second_tracer = tracer.scoped(second.clone());

        for i in 0..1000 {
            let target = if i % 2 == 0 {
                &first_tracer
            } else {
                &second_tracer
            };
            target.llm_response(&response_with_cost(0.0001, 1, 1, 0.5));
        }

        let snapshot = stats.snapshot();
        let total = snapshot.total();
        let expected_one = 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64
            + 0.0001_f32 as f64;
        let expected = Bucket {
            llm_calls: 1000,
            tokens_in: 1000,
            tokens_out: 1000,
            cost_usd: expected_one + expected_one,
            confidences: vec![0.5; 1000],
            warden_events: 0,
        };

        assert_eq!(total, expected);
        assert_eq!(total.llm_calls, 1000);
        assert_eq!(total.tokens_in, 1000);
        assert_eq!(total.tokens_out, 1000);
        assert_eq!(bucket_for(&snapshot, &first).cost_usd, expected_one);
        assert_eq!(bucket_for(&snapshot, &second).cost_usd, expected_one);
    }

    #[test]
    fn negative_and_nan_charges_do_not_reduce_cost() {
        let tracer = Tracer::with_capture();
        let stats = tracer.stats();
        let identity = AgentIdentity::new("alpha");
        let scoped = tracer.scoped(identity.clone());

        scoped.llm_response(&response_with_cost(-1.0, 10, 4, 0.5));
        scoped.llm_response(&response_with_cost(f32::NAN, 12, 6, 0.6));

        let log = scoped.captured_log();
        assert_eq!(log[0].1["cost_usd"].as_f64(), Some(-1.0));
        assert!(log[1].1["cost_usd"].is_null());
        assert_eq!(log[1].1["tokens_in"], 12);
        assert_eq!(log[1].1["tokens_out"], 6);

        let snapshot = stats.snapshot();
        let bucket = bucket_for(&snapshot, &identity);
        assert_eq!(bucket.llm_calls, 2);
        assert_eq!(bucket.tokens_in, 22);
        assert_eq!(bucket.tokens_out, 10);
        assert_eq!(bucket.cost_usd, 0.0);
        assert!(bucket.cost_usd >= 0.0);
        assert_eq!(snapshot.total().cost_usd, 0.0);
    }

    #[test]
    fn ward_actions_count_in_the_scoped_bucket_else_outside() {
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        let identity = AgentIdentity::new("alpha");
        let scoped = tracer.scoped(identity.clone());

        scoped.ward_action("guard", "worker", "timeout", "restart", "agent", 1);
        scoped.ward_action("guard", "worker", "timeout", "restart", "agent", 2);
        tracer.ward_action("guard", "worker", "timeout", "restart", "agent", 3);

        let snapshot = stats.snapshot();
        assert_eq!(bucket_for(&snapshot, &identity).warden_events, 2);
        assert_eq!(snapshot.outside_agent.warden_events, 1);
        assert_eq!(stats.warden_events(), 3);
    }

    #[test]
    fn scoped_agent_started_creates_a_zero_call_row() {
        let tracer = Tracer::counting();
        let stats = tracer.stats();
        let identity = AgentIdentity::new("alpha");
        let scoped = tracer.scoped(identity.clone());

        scoped.agent_started("alpha", 42);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.by_agent.len(), 1);
        assert_eq!(snapshot.by_agent[0].identity, identity);
        assert_eq!(snapshot.by_agent[0].bucket, Bucket::default());
        assert_eq!(snapshot.outside_agent, Bucket::default());
        assert_eq!(stats.llm_calls(), 0);
    }

    #[test]
    fn embed_and_search_count_calls_without_confidence() {
        let tracer = Tracer::with_capture();
        let stats = tracer.stats();
        let identity = AgentIdentity::new("alpha");
        let scoped = tracer.scoped(identity.clone());

        for operation in ["embed", "search"] {
            scoped.llm_response(&LLMResponseInfo {
                operation,
                confidence: AnswerConfidence::measured(1.0),
                cost_usd: 0.25,
                ..response(1.0)
            });
        }

        let snapshot = stats.snapshot();
        let bucket = bucket_for(&snapshot, &identity);
        assert_eq!(bucket.llm_calls, 2);
        assert_eq!(bucket.tokens_in, 20);
        assert_eq!(bucket.tokens_out, 8);
        assert_eq!(bucket.cost_usd, 0.5);
        assert!(bucket.confidences.is_empty());
        assert!(stats.confidences().is_empty());
        for (_, frame) in tracer.captured_log() {
            assert!(frame.get("confidence_origin").is_none());
            assert!(frame.get("origin").is_none());
        }
    }

    #[test]
    fn scoped_tracer_stamps_identity_on_every_listed_kind() {
        let tracer = Tracer::with_capture();
        let identity = AgentIdentity::new("alpha");
        let scoped = tracer.scoped(identity.clone());
        let request_id = "req-1";

        scoped.llm_request(request_id, "reason", "why");
        scoped.llm_response(&LLMResponseInfo {
            request_id,
            ..response(0.8)
        });
        scoped.agent_started("alpha", 7);
        scoped.handler_started("alpha", "handle");
        scoped.handler_completed("alpha", "handle", "ok", 5, Some(0.8));
        scoped.agent_shutdown("alpha", "done");
        scoped.agent_state_restored("alpha", &[], Some("ready"));
        scoped.ward_action("guard", "worker", "timeout", "restart", "agent", 1);

        let log = scoped.captured_log();
        assert_eq!(log.len(), 8);
        let expected_agent = serde_json::json!(identity.agent);
        let expected_instance_id = serde_json::json!(identity.instance_id.to_string());
        let expected_attempt = serde_json::json!(identity.attempt);
        for (event, frame) in &log {
            assert_eq!(frame["agent"], expected_agent, "{event}");
            assert_eq!(frame["instance_id"], expected_instance_id, "{event}");
            assert_eq!(frame["attempt"], expected_attempt, "{event}");
        }
    }
}
