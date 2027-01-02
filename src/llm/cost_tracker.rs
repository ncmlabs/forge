use crate::llm::CompletionResponse;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::watch;

#[derive(Clone)]
pub struct CostTracker {
    total_tokens_in: Arc<AtomicU32>,
    total_tokens_out: Arc<AtomicU32>,
    /// Accumulated cost as f64 bits, shared by clones. Keeping the fractional
    /// value (instead of truncating each call to whole microdollars) makes
    /// repeated sub-microdollar charges add up until they cross the limit.
    total_cost_usd_bits: Arc<AtomicU64>,
    budget_usd: Option<f32>,
    alert_at_pct: u32,
    /// Latched once a paid call crosses the limit or a broken charge fails
    /// closed. `true` is also broadcast to live sessions of the same run so
    /// they can cancel their drivers (#617).
    exhausted: watch::Sender<bool>,
    /// The `budget_exceeded` trace is emitted once per tracker.
    reported: Arc<AtomicBool>,
    /// The `alert_at_pct` warning is printed once per tracker (latch).
    warned: Arc<AtomicBool>,
    /// Attached by the executor/skill executor so the latch can be traced (#602).
    tracer: Arc<OnceLock<crate::tracer::Tracer>>,
}

impl CostTracker {
    pub fn new(budget_usd: Option<f32>, alert_at_pct: u32) -> Self {
        let (exhausted, _) = watch::channel(false);
        Self {
            total_tokens_in: Arc::new(AtomicU32::new(0)),
            total_tokens_out: Arc::new(AtomicU32::new(0)),
            total_cost_usd_bits: Arc::new(AtomicU64::new(0.0_f64.to_bits())),
            budget_usd,
            alert_at_pct,
            exhausted,
            reported: Arc::new(AtomicBool::new(false)),
            warned: Arc::new(AtomicBool::new(false)),
            tracer: Arc::new(OnceLock::new()),
        }
    }

    /// Attach the run's tracer so the first trip emits one `budget_exceeded`
    /// event with spent and limit. The first tracer attached wins; clones
    /// share the same slot.
    pub fn attach_tracer(&self, tracer: crate::tracer::Tracer) {
        let _ = self.tracer.set(tracer);
    }

    fn total_cost_f64(&self) -> f64 {
        f64::from_bits(self.total_cost_usd_bits.load(Ordering::SeqCst))
    }

    fn add_cost(&self, delta: f64) -> f64 {
        let mut current = self.total_cost_usd_bits.load(Ordering::SeqCst);
        loop {
            let new_value = f64::from_bits(current) + delta;
            match self.total_cost_usd_bits.compare_exchange_weak(
                current,
                new_value.to_bits(),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return new_value,
                Err(next) => current = next,
            }
        }
    }

    fn zero_budget(&self) -> bool {
        self.budget_usd.is_some_and(|b| b <= 0.0)
    }

    /// True once the run budget is exhausted. Exhaustion latches: once true,
    /// every clone reports true for the rest of the run. A limit of `0` is
    /// exhausted from the start for paid calls.
    pub fn is_exhausted(&self) -> bool {
        self.is_latched_exhausted() || self.zero_budget()
    }

    /// True when a limit was configured, including a zero limit.
    pub fn has_limit(&self) -> bool {
        self.budget_usd.is_some()
    }

    /// True only once exhaustion has actually latched (a paid call crossed
    /// the limit), without the zero-limit gate that `is_exhausted` applies.
    /// Used where free work must still run under a zero limit.
    pub fn is_latched_exhausted(&self) -> bool {
        *self.exhausted.borrow()
    }

    /// Subscribe to the run-budget latch so a live session can wait for any
    /// call in the run to reach the limit (#617).
    pub fn exhausted_watch(&self) -> watch::Receiver<bool> {
        self.exhausted.subscribe()
    }

    fn latch_exhausted(&self) {
        self.exhausted.send_replace(true);
    }

    fn report_trip(&self, spent: f32, budget: f32) {
        if !self.reported.swap(true, Ordering::SeqCst) {
            if let Some(tracer) = self.tracer.get() {
                tracer.budget_exceeded(spent, budget);
            }
        }
    }

    /// Print the alert threshold warning at most once per tracker (and its
    /// clones), latched the same way as exhaustion (#602).
    fn warn_alert_once(&self, spent: f32, budget: f32, pct: u32) {
        if !self.warned.swap(true, Ordering::SeqCst) {
            eprintln!(
                "[forge] budget warning: ${} spent of ${} ({:.0}%)",
                format_usd(spent),
                format_usd(budget),
                pct
            );
        }
    }

    /// Return the latched budget error, if the tracker is exhausted, and emit
    /// the one-time `budget_exceeded` trace event.
    pub fn check_exhausted(&self) -> Result<(), BudgetError> {
        if !self.is_exhausted() {
            return Ok(());
        }
        Err(self.budget_error())
    }

    /// Build the current budget error from the tracker's total and emit the
    /// one-time `budget_exceeded` trace event at the same total. Callers use
    /// this after a latch so the error and trace include every admitted call
    /// charged since the latch.
    pub fn budget_error(&self) -> BudgetError {
        let budget = self.budget_usd.unwrap_or(0.0);
        let spent = self.total_cost_f64() as f32;
        self.report_trip(spent, budget);
        BudgetError::Exceeded { spent, budget }
    }

    pub fn record(&self, resp: &CompletionResponse) -> Result<(), BudgetError> {
        self.record_usage(resp.tokens_in, resp.tokens_out, resp.cost_usd)
    }

    /// Accumulate one call's tokens and cost. Used directly by paths without a
    /// `CompletionResponse` behind them — embeddings report input tokens and a
    /// cost only.
    pub fn record_usage(
        &self,
        tokens_in: u32,
        tokens_out: u32,
        cost_usd: f32,
    ) -> Result<(), BudgetError> {
        self.total_tokens_in.fetch_add(tokens_in, Ordering::Relaxed);
        self.total_tokens_out
            .fetch_add(tokens_out, Ordering::Relaxed);

        // A zero-cost call (plain mock) never exhausts or trips the latch.
        if cost_usd == 0.0 {
            return Ok(());
        }
        // A non-finite or negative charge is a broken provider accounting
        // result. With a budget configured, fail closed and latch exhaustion;
        // without one, record zero cost and continue as before.
        if !cost_usd.is_finite() || cost_usd < 0.0 {
            let Some(budget) = self.budget_usd else {
                return Ok(());
            };
            self.latch_exhausted();
            return Err(BudgetError::Exceeded {
                spent: self.total_cost_f64() as f32,
                budget,
            });
        }

        let new_total = self.add_cost(cost_usd as f64);
        let new_total_usd = new_total as f32;

        if let Some(budget) = self.budget_usd {
            let budget_f64 = budget as f64;
            if budget_f64 <= 0.0 || new_total >= budget_f64 {
                self.latch_exhausted();
                return Err(BudgetError::Exceeded {
                    spent: new_total_usd,
                    budget,
                });
            }

            let pct = (new_total / budget_f64 * 100.0) as u32;
            if pct >= self.alert_at_pct {
                self.warn_alert_once(new_total_usd, budget, pct);
            }
        }

        Ok(())
    }

    pub fn summary(&self) -> CostSummary {
        CostSummary {
            total_tokens_in: self.total_tokens_in.load(Ordering::Relaxed),
            total_tokens_out: self.total_tokens_out.load(Ordering::Relaxed),
            total_cost_usd: self.total_cost_f64() as f32,
            budget_usd: self.budget_usd,
        }
    }
}

/// Format a USD amount for budget errors/warnings: four decimals, switching
/// to scientific notation below $0.0001 so tiny `spent`/`budget` values stay
/// distinguishable instead of both rendering as `$0.0000`.
pub fn format_usd(value: f32) -> String {
    if value.abs() < 0.0001 {
        format!("{value:.4e}")
    } else {
        format!("{value:.4}")
    }
}

/// True when at least one provider reachable by *this call* (default, phase
/// or capability chain plus its per-provider fallback chain) can charge. An
/// unrelated priced provider elsewhere in the registry must not block a free
/// call.
pub fn providers_may_charge(
    providers: &crate::llm::registry::ProviderRegistry,
    hint: Option<&crate::llm::CapabilityHint>,
) -> bool {
    providers.reachable_providers(hint).into_iter().any(|name| {
        providers.get(&name).is_some_and(|provider| {
            let caps = provider.capabilities();
            caps.cost_per_1k_input_tokens > 0.0 || caps.cost_per_1k_output_tokens > 0.0
        })
    })
}

#[derive(Debug, Clone)]
pub struct CostSummary {
    pub total_tokens_in: u32,
    pub total_tokens_out: u32,
    pub total_cost_usd: f32,
    pub budget_usd: Option<f32>,
}

impl std::fmt::Display for CostSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tokens: {}↑ {}↓  cost: ${:.4}{}",
            self.total_tokens_in,
            self.total_tokens_out,
            self.total_cost_usd,
            self.budget_usd
                .map(|b| format!(" / ${:.4}", b))
                .unwrap_or_default()
        )
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum BudgetError {
    #[error(
        "budget exceeded: spent ${} of ${}",
        format_usd(*spent),
        format_usd(*budget)
    )]
    Exceeded { spent: f32, budget: f32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_response(cost: f32, tokens_in: u32, tokens_out: u32) -> CompletionResponse {
        CompletionResponse {
            content: "test".to_string(),
            tool_calls: vec![],
            tokens_in,
            tokens_out,
            latency_ms: 1,
            model_used: "mock".to_string(),
            provider_name: "mock".to_string(),
            cost_usd: cost,
            confidence: crate::llm::AnswerConfidence::mock(0.85),
        }
    }

    #[test]
    fn budget_exceeded() {
        let tracker = CostTracker::new(Some(0.001), 80);
        let resp = mock_response(0.002, 100, 50);
        let result = tracker.record(&resp);
        assert!(matches!(result, Err(BudgetError::Exceeded { .. })));
    }

    #[test]
    fn no_budget_never_exceeds() {
        let tracker = CostTracker::new(None, 80);
        let resp = mock_response(100.0, 1000, 1000);
        assert!(tracker.record(&resp).is_ok());
    }

    #[test]
    fn summary_accumulates() {
        let tracker = CostTracker::new(Some(10.0), 80);
        tracker.record(&mock_response(0.001, 100, 50)).unwrap();
        tracker.record(&mock_response(0.002, 200, 100)).unwrap();
        let s = tracker.summary();
        assert_eq!(s.total_tokens_in, 300);
        assert_eq!(s.total_tokens_out, 150);
        assert!((s.total_cost_usd - 0.003).abs() < 0.0001);
    }

    #[test]
    fn record_usage_accumulates_tokens_without_a_completion() {
        // Embeddings report input tokens and a cost only.
        let tracker = CostTracker::new(None, 100);
        tracker.record_usage(120, 0, 0.0001).unwrap();
        let s = tracker.summary();
        assert_eq!(s.total_tokens_in, 120);
        assert_eq!(s.total_tokens_out, 0);
        assert!((s.total_cost_usd - 0.0001).abs() < 1e-6);
    }

    #[test]
    fn summary_display() {
        let tracker = CostTracker::new(Some(5.0), 80);
        tracker.record(&mock_response(0.0012, 500, 200)).unwrap();
        let display = tracker.summary().to_string();
        assert!(display.contains("500↑"));
        assert!(display.contains("200↓"));
        assert!(display.contains("$5.0000"));
    }

    #[test]
    fn sub_microdollar_charges_accumulate_and_exhaust() {
        let tracker = CostTracker::new(Some(0.001), 80);
        // Each call is below one microdollar; 2500 of them must cross $0.001.
        let mut crossed = false;
        for _ in 0..3000 {
            if tracker.record_usage(0, 0, 0.0000004).is_err() {
                crossed = true;
                break;
            }
        }
        assert!(
            crossed,
            "sub-microdollar charges must accumulate to the limit"
        );
        assert!(tracker.summary().total_cost_usd >= 0.001);
    }

    #[test]
    fn exhaustion_latches_across_clones() {
        let tracker = CostTracker::new(Some(0.001), 80);
        let clone = tracker.clone();
        tracker.record_usage(0, 0, 0.002).unwrap_err();
        assert!(tracker.is_exhausted());
        assert!(clone.is_exhausted());
        // A clone with zero cost stays exhausted.
        clone.record_usage(0, 0, 0.0).unwrap();
        assert!(tracker.is_exhausted());
    }

    #[test]
    fn zero_limit_is_exhausted_from_the_start() {
        let tracker = CostTracker::new(Some(0.0), 80);
        assert!(tracker.is_exhausted());
        assert!(matches!(
            tracker.check_exhausted(),
            Err(BudgetError::Exceeded { budget, .. }) if budget == 0.0
        ));
        assert!(matches!(
            tracker.record_usage(10, 10, 0.01),
            Err(BudgetError::Exceeded { .. })
        ));
    }

    #[test]
    fn zero_cost_calls_never_exhaust() {
        let tracker = CostTracker::new(Some(0.001), 80);
        for _ in 0..10_000 {
            tracker.record_usage(1, 1, 0.0).unwrap();
        }
        assert!(!tracker.is_exhausted());
        assert_eq!(tracker.summary().total_tokens_in, 10_000);
        assert_eq!(tracker.summary().total_cost_usd, 0.0);
    }

    #[test]
    fn zero_limit_zero_cost_call_is_never_refused() {
        let tracker = CostTracker::new(Some(0.0), 80);
        tracker.record_usage(1, 1, 0.0).unwrap();
        assert_eq!(tracker.summary().total_cost_usd, 0.0);
    }

    #[test]
    fn alert_warning_latch_is_shared_by_clones() {
        let tracker = CostTracker::new(Some(10.0), 0);
        let clone = tracker.clone();
        tracker.record_usage(0, 0, 0.1).unwrap();
        assert!(
            tracker.warned.load(Ordering::SeqCst),
            "first call crossing the alert threshold latches the warning"
        );
        // Further calls on any clone must not re-print it.
        clone.record_usage(0, 0, 0.1).unwrap();
        tracker.record_usage(0, 0, 0.1).unwrap();
        assert!(clone.warned.load(Ordering::SeqCst));
    }

    #[test]
    fn non_finite_and_negative_charges_fail_closed_with_a_budget() {
        for charge in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5] {
            let tracker = CostTracker::new(Some(1.0), 80);
            let err = tracker
                .record_usage(10, 5, charge)
                .expect_err("broken charge must fail closed with a budget");
            assert!(matches!(err, BudgetError::Exceeded { .. }));
            assert!(tracker.is_exhausted());
            assert_eq!(tracker.summary().total_cost_usd, 0.0);
            assert!(tracker.summary().total_cost_usd.is_finite());
        }
    }

    #[test]
    fn non_finite_and_negative_charges_record_zero_without_a_budget() {
        for charge in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5] {
            let tracker = CostTracker::new(None, 80);
            tracker
                .record_usage(10, 5, charge)
                .expect("no budget keeps the previous zero-cost behavior");
            assert!(!tracker.is_exhausted());
            assert_eq!(tracker.summary().total_cost_usd, 0.0);
        }
    }
}
