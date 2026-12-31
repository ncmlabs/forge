// Cost aggregator for token economy visibility (issue #142, Principle III).
// Subscribes to the trace event broadcast channel and maintains running totals
// for tokens, cost, confidence, broken down by operation/provider/model/agent.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, RwLock};

pub type SharedCostAggregator = Arc<RwLock<CostAggregator>>;

#[derive(Debug, Default, Clone)]
pub struct OpStats {
    pub calls: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: f64,
    pub confidence_sum: f64,
    /// Calls with a known confidence; unknown (`null`) calls are not averaged.
    pub confidence_count: u64,
}

impl OpStats {
    fn record(&mut self, tokens_in: u64, tokens_out: u64, cost_usd: f64, confidence: Option<f64>) {
        self.calls += 1;
        self.tokens_in += tokens_in;
        self.tokens_out += tokens_out;
        self.cost_usd += cost_usd;
        if let Some(confidence) = confidence {
            self.confidence_sum += confidence;
            self.confidence_count += 1;
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let avg_confidence = if self.confidence_count > 0 {
            serde_json::json!(
                (self.confidence_sum / self.confidence_count as f64 * 1000.0).round() / 1000.0
            )
        } else {
            serde_json::Value::Null
        };
        serde_json::json!({
            "calls": self.calls,
            "tokens_in": self.tokens_in,
            "tokens_out": self.tokens_out,
            "cost_usd": self.cost_usd,
            "avg_confidence": avg_confidence,
        })
    }
}

pub struct CostAggregator {
    pub total_calls: u64,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_cost_usd: f64,
    pub by_operation: HashMap<String, OpStats>,
    pub by_provider_model: HashMap<String, OpStats>,
    pub by_agent: HashMap<String, OpStats>,
    /// Per-`(agent, schedule)` cost attribution (issue #336). Populated only
    /// when an LLM trace event carries a `schedule_name` field — full
    /// WakeService-side threading is a follow-up; until then this surface stays
    /// empty rather than mis-attributing.
    pub by_schedule: HashMap<(String, String), OpStats>,
    /// Per-routing-phase aggregation (issue #361). Keyed by phase name
    /// (`plan`, `implement`, `classify`, `review`, `ops_investigate`, …).
    /// Empty until `reason "..." for <phase>` calls start emitting events.
    pub by_phase: HashMap<String, OpStats>,
    /// Per-`(phase, provider)` aggregation (issue #361). Surfaces in the
    /// observer cost dashboard so operators can see, e.g., that `plan` ran
    /// 80% on `sonnet` and 20% on `gpt-4o` after a fallback episode.
    pub by_phase_provider: HashMap<(String, String), OpStats>,
    /// Count of `schedule_skipped_budget` events per `(agent, schedule)` — the
    /// "saved by budget gate" tally (issue #336). Accurate, no threading needed.
    pub budget_gate_skips: HashMap<(String, String), u64>,
    /// Count of `schedule_skipped_concurrent` events per `(agent, schedule)`.
    pub concurrent_skips: HashMap<(String, String), u64>,
    /// Confidence histogram: 10 buckets for [0.0–0.1), [0.1–0.2), ..., [0.9–1.0]
    pub confidence_buckets: [u64; 10],
    started_at: Instant,
}

impl Default for CostAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl CostAggregator {
    pub fn new() -> Self {
        Self {
            total_calls: 0,
            total_tokens_in: 0,
            total_tokens_out: 0,
            total_cost_usd: 0.0,
            by_operation: HashMap::new(),
            by_provider_model: HashMap::new(),
            by_agent: HashMap::new(),
            by_schedule: HashMap::new(),
            by_phase: HashMap::new(),
            by_phase_provider: HashMap::new(),
            budget_gate_skips: HashMap::new(),
            concurrent_skips: HashMap::new(),
            confidence_buckets: [0; 10],
            started_at: Instant::now(),
        }
    }

    pub fn record_llm_event(&mut self, event: &serde_json::Value) {
        let tokens_in = event["tokens_in"].as_u64().unwrap_or(0);
        let tokens_out = event["tokens_out"].as_u64().unwrap_or(0);
        let cost_usd = event["cost_usd"].as_f64().unwrap_or(0.0);
        let confidence = event["confidence"].as_f64();

        self.total_calls += 1;
        self.total_tokens_in += tokens_in;
        self.total_tokens_out += tokens_out;
        self.total_cost_usd += cost_usd;

        // Confidence histogram: unknown values have no bucket.
        if let Some(confidence) = confidence {
            let bucket = ((confidence * 10.0) as usize).min(9);
            self.confidence_buckets[bucket] += 1;
        }

        // By operation
        if let Some(op) = event["operation"].as_str() {
            self.by_operation
                .entry(op.to_string())
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);
        }

        // By provider/model
        if let (Some(provider), Some(model)) = (event["provider"].as_str(), event["model"].as_str())
        {
            let key = format!("{}/{}", provider, model);
            self.by_provider_model
                .entry(key)
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);
        }

        // By agent
        if let Some(agent) = event["agent"].as_str() {
            self.by_agent
                .entry(agent.to_string())
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);
        } else {
            self.by_agent
                .entry("(anonymous)".to_string())
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);
        }

        // By schedule (populated only when the LLM event carries schedule context).
        if let (Some(agent), Some(schedule)) =
            (event["agent"].as_str(), event["schedule_name"].as_str())
        {
            self.by_schedule
                .entry((agent.to_string(), schedule.to_string()))
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);
        }

        // By phase + (phase, provider) — issue #361. Populated only when the
        // call-site declared `for <phase>`; bare `reason`/`classify` calls
        // (and skill/embedding events) still record the totals above but
        // skip these slices, leaving them honestly empty.
        if let Some(phase) = event["phase"].as_str() {
            self.by_phase
                .entry(phase.to_string())
                .or_default()
                .record(tokens_in, tokens_out, cost_usd, confidence);

            if let Some(provider) = event["provider"].as_str() {
                self.by_phase_provider
                    .entry((phase.to_string(), provider.to_string()))
                    .or_default()
                    .record(tokens_in, tokens_out, cost_usd, confidence);
            }
        }
    }

    /// Record a `schedule_skipped_budget` event — increments the "saved by
    /// budget gate" tally for the `(agent, schedule)` pair.
    pub fn record_budget_skip(&mut self, event: &serde_json::Value) {
        if let (Some(agent), Some(schedule)) = (event["agent"].as_str(), event["schedule"].as_str())
        {
            *self
                .budget_gate_skips
                .entry((agent.to_string(), schedule.to_string()))
                .or_insert(0) += 1;
        }
    }

    /// Record a `schedule_skipped_concurrent` event.
    pub fn record_concurrent_skip(&mut self, event: &serde_json::Value) {
        if let (Some(agent), Some(schedule)) = (event["agent"].as_str(), event["schedule"].as_str())
        {
            *self
                .concurrent_skips
                .entry((agent.to_string(), schedule.to_string()))
                .or_insert(0) += 1;
        }
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let uptime_secs = self.started_at.elapsed().as_secs_f64();
        let tokens_per_sec = if uptime_secs > 0.0 {
            (self.total_tokens_out as f64 / uptime_secs * 10.0).round() / 10.0
        } else {
            0.0
        };

        let by_operation: serde_json::Map<String, serde_json::Value> = self
            .by_operation
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect();

        let by_provider_model: serde_json::Map<String, serde_json::Value> = self
            .by_provider_model
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect();

        let by_agent: serde_json::Map<String, serde_json::Value> = self
            .by_agent
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect();

        let by_schedule: Vec<serde_json::Value> = self
            .by_schedule
            .iter()
            .map(|((agent, schedule), stats)| {
                let mut v = stats.to_json();
                if let serde_json::Value::Object(ref mut m) = v {
                    m.insert("agent".into(), serde_json::json!(agent));
                    m.insert("schedule".into(), serde_json::json!(schedule));
                }
                v
            })
            .collect();

        let by_phase: serde_json::Map<String, serde_json::Value> = self
            .by_phase
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect();

        let by_phase_provider: Vec<serde_json::Value> = self
            .by_phase_provider
            .iter()
            .map(|((phase, provider), stats)| {
                let mut v = stats.to_json();
                if let serde_json::Value::Object(ref mut m) = v {
                    m.insert("phase".into(), serde_json::json!(phase));
                    m.insert("provider".into(), serde_json::json!(provider));
                }
                v
            })
            .collect();

        let budget_gate_skips: Vec<serde_json::Value> = self
            .budget_gate_skips
            .iter()
            .map(|((agent, schedule), count)| {
                serde_json::json!({
                    "agent": agent,
                    "schedule": schedule,
                    "count": count,
                })
            })
            .collect();

        let concurrent_skips: Vec<serde_json::Value> = self
            .concurrent_skips
            .iter()
            .map(|((agent, schedule), count)| {
                serde_json::json!({
                    "agent": agent,
                    "schedule": schedule,
                    "count": count,
                })
            })
            .collect();

        serde_json::json!({
            "totals": {
                "calls": self.total_calls,
                "tokens_in": self.total_tokens_in,
                "tokens_out": self.total_tokens_out,
                "cost_usd": (self.total_cost_usd * 10000.0).round() / 10000.0,
            },
            "tokens_per_sec": tokens_per_sec,
            "by_operation": by_operation,
            "by_provider_model": by_provider_model,
            "by_agent": by_agent,
            "by_schedule": by_schedule,
            "by_phase": by_phase,
            "by_phase_provider": by_phase_provider,
            "budget_gate_skips": budget_gate_skips,
            "concurrent_skips": concurrent_skips,
            "confidence_histogram": self.confidence_buckets,
            "uptime_secs": (uptime_secs * 10.0).round() / 10.0,
        })
    }
}

/// Spawn a background task that listens to trace events and aggregates LLM costs.
pub fn spawn_cost_listener(
    events_rx: broadcast::Receiver<String>,
    aggregator: SharedCostAggregator,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = events_rx;
        loop {
            match rx.recv().await {
                Ok(json_str) => {
                    if let Ok(event) = serde_json::from_str::<serde_json::Value>(&json_str) {
                        match event["event"].as_str() {
                            Some("llm_response") => {
                                aggregator.write().await.record_llm_event(&event);
                            }
                            Some("schedule_skipped_budget") => {
                                aggregator.write().await.record_budget_skip(&event);
                            }
                            Some("schedule_skipped_concurrent") => {
                                aggregator.write().await.record_concurrent_skip(&event);
                            }
                            _ => {}
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    eprintln!("[cost_aggregator] lagged, skipped {} events", n);
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_schedule_populates_when_schedule_name_present() {
        let mut agg = CostAggregator::new();
        let event = serde_json::json!({
            "event": "llm_response",
            "agent": "sensei",
            "schedule_name": "mastery_review",
            "tokens_in": 100,
            "tokens_out": 50,
            "cost_usd": 0.001,
            "confidence": 0.8,
            "operation": "decide",
            "provider": "anthropic",
            "model": "claude-opus",
        });
        agg.record_llm_event(&event);
        let stats = agg
            .by_schedule
            .get(&("sensei".to_string(), "mastery_review".to_string()))
            .expect("by_schedule must contain attribution");
        assert_eq!(stats.calls, 1);
        assert_eq!(stats.tokens_in, 100);
    }

    #[test]
    fn unknown_confidence_is_null_average_and_no_histogram() {
        let mut agg = CostAggregator::new();
        let event = serde_json::json!({
            "event": "llm_response", "tokens_in": 10, "tokens_out": 5,
            "cost_usd": 0.001, "confidence": serde_json::Value::Null,
            "operation": "reason", "provider": "mock", "model": "mock",
        });
        agg.record_llm_event(&event);
        assert_eq!(
            agg.by_operation["reason"].to_json()["avg_confidence"],
            serde_json::Value::Null
        );
        assert!(agg.confidence_buckets.iter().all(|&b| b == 0));
        assert_eq!(agg.total_calls, 1);
        // A known value after an unknown one averages over known values only.
        let mut event2 = event.clone();
        event2["confidence"] = serde_json::json!(0.8);
        agg.record_llm_event(&event2);
        assert_eq!(
            agg.by_operation["reason"].to_json()["avg_confidence"],
            serde_json::json!(0.8)
        );
    }

    #[test]
    fn by_schedule_stays_empty_without_schedule_name() {
        let mut agg = CostAggregator::new();
        let event = serde_json::json!({
            "event": "llm_response",
            "agent": "sensei",
            "tokens_in": 100,
            "tokens_out": 50,
            "cost_usd": 0.001,
            "confidence": 0.8,
            "operation": "decide",
            "provider": "anthropic",
            "model": "claude-opus",
        });
        agg.record_llm_event(&event);
        assert!(agg.by_schedule.is_empty());
        // Totals still record so the general cost tiles stay accurate.
        assert_eq!(agg.total_calls, 1);
    }

    // ── #361 — per-phase slices ──────────────────────────────────────

    #[test]
    fn by_phase_populates_when_phase_present() {
        let mut agg = CostAggregator::new();
        let event = serde_json::json!({
            "event": "llm_response",
            "agent": "implementer",
            "phase": "implement",
            "tokens_in": 200,
            "tokens_out": 300,
            "cost_usd": 0.012,
            "confidence": 0.7,
            "operation": "reason",
            "provider": "gpt-4o",
            "model": "gpt-4o",
        });
        agg.record_llm_event(&event);
        let phase_stats = agg.by_phase.get("implement").expect("by_phase populated");
        assert_eq!(phase_stats.calls, 1);
        assert_eq!(phase_stats.tokens_in, 200);
        let pair = agg
            .by_phase_provider
            .get(&("implement".to_string(), "gpt-4o".to_string()))
            .expect("by_phase_provider populated");
        assert_eq!(pair.calls, 1);
        assert_eq!(pair.cost_usd, 0.012);
    }

    #[test]
    fn by_phase_stays_empty_without_phase_field() {
        // Bare reason calls and skill/embedding events lack `phase`. Totals
        // and the older slices still update; only the phase slices skip.
        let mut agg = CostAggregator::new();
        let event = serde_json::json!({
            "event": "llm_response",
            "agent": "anonymous",
            "tokens_in": 50,
            "tokens_out": 25,
            "cost_usd": 0.001,
            "confidence": 0.8,
            "operation": "reason",
            "provider": "anthropic",
            "model": "claude-haiku",
        });
        agg.record_llm_event(&event);
        assert!(agg.by_phase.is_empty());
        assert!(agg.by_phase_provider.is_empty());
        assert_eq!(agg.total_calls, 1);
        assert!(agg.by_provider_model.contains_key("anthropic/claude-haiku"));
    }

    #[test]
    fn by_phase_provider_splits_when_chain_falls_through() {
        // Realistic clone-dev shape: plan ran twice, first time on sonnet,
        // second time fell through to gpt-4o. Dashboard needs to see both
        // attribution rows.
        let mut agg = CostAggregator::new();
        let sonnet_event = serde_json::json!({
            "event": "llm_response",
            "phase": "plan",
            "provider": "sonnet",
            "model": "claude-sonnet-4",
            "tokens_in": 100, "tokens_out": 100,
            "cost_usd": 0.005, "confidence": 0.9,
        });
        let gpt_event = serde_json::json!({
            "event": "llm_response",
            "phase": "plan",
            "provider": "gpt-4o",
            "model": "gpt-4o",
            "tokens_in": 100, "tokens_out": 100,
            "cost_usd": 0.008, "confidence": 0.85,
        });
        agg.record_llm_event(&sonnet_event);
        agg.record_llm_event(&gpt_event);

        let by_phase = agg.by_phase.get("plan").expect("plan in by_phase");
        assert_eq!(by_phase.calls, 2);
        assert!(
            (by_phase.cost_usd - 0.013).abs() < 1e-9,
            "summed cost ≈ 0.013, got {}",
            by_phase.cost_usd
        );

        let snap = agg.snapshot();
        let rows = snap["by_phase_provider"]
            .as_array()
            .expect("by_phase_provider is array");
        assert_eq!(rows.len(), 2);
        let phases: Vec<&str> = rows.iter().filter_map(|r| r["phase"].as_str()).collect();
        assert!(phases.iter().all(|p| *p == "plan"));
    }

    #[test]
    fn budget_and_concurrent_skip_counters_accumulate() {
        let mut agg = CostAggregator::new();
        let budget = serde_json::json!({
            "event": "schedule_skipped_budget",
            "agent": "sensei",
            "schedule": "mastery_review",
            "budget_state": "over",
        });
        let concurrent = serde_json::json!({
            "event": "schedule_skipped_concurrent",
            "agent": "sensei",
            "schedule": "mastery_review",
            "held_by": "instance-B",
        });
        agg.record_budget_skip(&budget);
        agg.record_budget_skip(&budget);
        agg.record_concurrent_skip(&concurrent);

        let key = ("sensei".to_string(), "mastery_review".to_string());
        assert_eq!(agg.budget_gate_skips.get(&key), Some(&2));
        assert_eq!(agg.concurrent_skips.get(&key), Some(&1));

        let snap = agg.snapshot();
        let budget_arr = snap["budget_gate_skips"].as_array().unwrap();
        assert_eq!(budget_arr.len(), 1);
        assert_eq!(budget_arr[0]["count"], 2);
    }
}
