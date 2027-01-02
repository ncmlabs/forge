// Regression tests for #847: model-call totals must not depend on a broadcast
// channel that overwrites events when a slow reader falls behind.

use std::sync::Arc;

use forge::tracer::{AgentIdentity, LLMResponseInfo, Tracer};

const RESPONSE: LLMResponseInfo<'static> = LLMResponseInfo {
    operation: "reason",
    provider: "mock",
    model: "mock-model",
    tokens_in: 10,
    tokens_out: 4,
    cost_usd: 0.25,
    confidence: forge::llm::AnswerConfidence::measured(0.8),
    agent_name: Some("worker"),
    request_id: "req-847",
    phase: None,
};

#[test]
fn burst_of_events_does_not_drop_llm_response_from_cost_totals() {
    let (events_tx, _slow_rx) = tokio::sync::broadcast::channel::<String>(256);
    let tracer = Tracer::with_live(events_tx);
    let aggregator = tracer
        .cost_aggregator()
        .expect("live tracer carries the cost aggregator");

    tracer.llm_response(&RESPONSE);
    for i in 0..300 {
        tracer.say(&format!("noise {i}"));
    }

    let agg = aggregator.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        agg.total_calls, 1,
        "llm_response must stay in the totals behind 300 other events"
    );
    assert_eq!(agg.total_tokens_in, 10);
    assert_eq!(agg.total_tokens_out, 4);
    assert!((agg.total_cost_usd - 0.25).abs() < 1e-9);
    let snapshot = agg.snapshot();
    assert_eq!(snapshot["totals"]["calls"], 1);
    assert_eq!(snapshot["totals"]["tokens_in"], 10);
    assert_eq!(snapshot["totals"]["tokens_out"], 4);
    assert_eq!(snapshot["totals"]["cost_usd"], 0.25);
}

#[test]
fn child_and_cloned_tracers_count_each_event_once() {
    let (events_tx, _rx) = tokio::sync::broadcast::channel::<String>(16);
    let parent = Tracer::with_live(events_tx);
    let child = parent.scoped(AgentIdentity::new("worker"));
    let cloned = parent.clone();
    let aggregator = parent
        .cost_aggregator()
        .expect("live tracer carries the cost aggregator");
    assert!(Arc::ptr_eq(
        &aggregator,
        &child
            .cost_aggregator()
            .expect("child shares the cost aggregator")
    ));
    assert!(Arc::ptr_eq(
        &aggregator,
        &cloned
            .cost_aggregator()
            .expect("clone shares the cost aggregator")
    ));

    child.llm_response(&RESPONSE);
    {
        let agg = aggregator.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            agg.total_calls, 1,
            "one event through the child counts once"
        );
        assert_eq!(agg.total_cost_usd, 0.25);
        assert_eq!(agg.by_agent["worker"].calls, 1);
    }

    cloned.llm_response(&RESPONSE);
    child.schedule_skipped_budget("worker", "digest", "over");
    child.schedule_skipped_concurrent("worker", "digest", "other");

    let agg = aggregator.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(agg.total_calls, 2, "each llm_response is counted once");
    assert_eq!(agg.total_tokens_in, 20);
    assert_eq!(agg.total_cost_usd, 0.5);
    let key = ("worker".to_string(), "digest".to_string());
    assert_eq!(agg.budget_gate_skips.get(&key), Some(&1));
    assert_eq!(agg.concurrent_skips.get(&key), Some(&1));
}
