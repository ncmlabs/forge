// FORGE confidence model — issue #7
// Every runtime value carries confidence metadata.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::ConfidenceSource;

// ── Value ───────────────────────────────────────────────────

/// Runtime value representation for FORGE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Value {
    Text(String),
    Number(f64),
    Bool(bool),
    Unit,
    List(Vec<ConfidentValue>),
    Record(#[serde(serialize_with = "serialize_sorted_record")] HashMap<String, ConfidentValue>),
    Array(Vec<ConfidentValue>),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Text(s) => write!(f, "{s}"),
            Value::Number(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Unit => write!(f, "()"),
            Value::List(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", item.value)?;
                }
                write!(f, "]")
            }
            Value::Record(fields) => {
                // When a Record has a single field, display just the value.
                // This handles flow stage outputs (wrapped as Records by the
                // executor) being interpolated in strings or stored via
                // data.store — users expect the inner text, not {key: value}.
                if fields.len() == 1 {
                    let val = fields.values().next().unwrap();
                    return write!(f, "{}", val.value);
                }
                // Multi-field Records: join values with newlines in field-name
                // order so the same record always renders the same text. The
                // _type tag sorts before _value, so a constructor's type name
                // comes first.
                let mut entries: Vec<(&String, &ConfidentValue)> = fields.iter().collect();
                entries.sort_by_key(|(name, _)| name.as_str());
                let mut first = true;
                for (_, v) in entries {
                    if !first {
                        writeln!(f)?;
                    }
                    first = false;
                    write!(f, "{}", v.value)?;
                }
                Ok(())
            }
            Value::Array(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", item.value)?;
                }
                write!(f, "]")
            }
        }
    }
}

fn serialize_sorted_record<S>(
    fields: &HashMap<String, ConfidentValue>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    fields
        .iter()
        .collect::<BTreeMap<_, _>>()
        .serialize(serializer)
}

// ── ConfidentValue ──────────────────────────────────────────

/// A runtime value paired with confidence metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfidentValue {
    pub value: Value,
    pub confidence: f32,
    pub source: ConfidenceSource,
}

// ── Predicates ──────────────────────────────────────────────

impl ConfidentValue {
    /// Lower this value, and every value nested in lists, arrays and records,
    /// to at most `max` (#827). Values already at or below `max` keep their
    /// confidence and source. A `max` of `1.0` or more returns the value
    /// unchanged without walking it.
    pub fn capped(mut self, max: f32) -> Self {
        if max >= 1.0 {
            return self;
        }
        fn lower(value: &mut ConfidentValue, max: f32) {
            if value.confidence > max {
                value.confidence = max;
                value.source = ConfidenceSource::Derived(max);
            }
            match &mut value.value {
                Value::List(items) | Value::Array(items) => {
                    for item in items {
                        lower(item, max);
                    }
                }
                Value::Record(fields) => {
                    for field in fields.values_mut() {
                        lower(field, max);
                    }
                }
                Value::Text(_) | Value::Number(_) | Value::Bool(_) | Value::Unit => {}
            }
        }
        lower(&mut self, max);
        self
    }

    /// High confidence: >= 0.8
    pub fn sure(&self) -> bool {
        self.confidence >= 0.8
    }

    /// Confidence >= custom threshold
    pub fn sure_above(&self, threshold: f32) -> bool {
        self.confidence >= threshold
    }

    /// Medium confidence: 0.5 <= c < 0.8
    pub fn unsure(&self) -> bool {
        self.confidence >= 0.5 && self.confidence < 0.8
    }

    /// Low confidence: < 0.5
    pub fn unreliable(&self) -> bool {
        self.confidence < 0.5
    }

    /// Contradictory signals: ConsensusAgreement source with agreement < 0.6
    pub fn conflicted(&self) -> bool {
        matches!(self.source, ConfidenceSource::ConsensusAgreement(a) if a < 0.6)
    }
}

// ── Constructors ────────────────────────────────────────────

fn clamp_confidence(c: f32) -> f32 {
    c.clamp(0.0, 1.0)
}

impl ConfidentValue {
    /// Create a deterministic value (literals, sure computations) — confidence
    /// is 1.0. A `pure` function result is capped by its arguments (#827).
    pub fn deterministic(value: Value) -> Self {
        Self {
            value,
            confidence: 1.0,
            source: ConfidenceSource::Deterministic,
        }
    }

    /// Create from LLM output with a confidence score.
    pub fn from_llm(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence);
        Self {
            value,
            confidence,
            source: ConfidenceSource::LLMDirect(confidence),
        }
    }

    /// Create from consensus of multiple agents.
    pub fn from_consensus(value: Value, agreement: f32) -> Self {
        let agreement = clamp_confidence(agreement);
        Self {
            value,
            confidence: agreement,
            source: ConfidenceSource::ConsensusAgreement(agreement),
        }
    }

    /// Derive confidence from an upstream value (propagation).
    pub fn derived(value: Value, upstream_confidence: f32) -> Self {
        let confidence = clamp_confidence(upstream_confidence);
        Self {
            value,
            confidence,
            source: ConfidenceSource::Derived(confidence),
        }
    }

    /// Create from CLI exec result — never deterministic (Principle I).
    /// Exit code 0 → 0.9 confidence, non-zero → 0.3.
    pub fn from_exec(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence).min(0.95);
        Self {
            value,
            confidence,
            source: ConfidenceSource::ExecResult(confidence),
        }
    }

    /// Create a default AgentResult with all fields at zero/empty values.
    pub fn default_agent_result() -> Self {
        let fields = Self::default_agent_result_fields();
        Self {
            value: Value::Record(fields),
            confidence: 0.0,
            source: ConfidenceSource::Derived(0.0),
        }
    }

    /// Build the default fields HashMap for AgentResult.
    pub fn default_agent_result_fields() -> HashMap<String, ConfidentValue> {
        let mut fields = HashMap::new();
        fields.insert(
            "plan".to_string(),
            ConfidentValue::deterministic(Value::Text(String::new())),
        );
        fields.insert(
            "patch_summary".to_string(),
            ConfidentValue::deterministic(Value::Text(String::new())),
        );
        fields.insert(
            "files_changed".to_string(),
            ConfidentValue::deterministic(Value::Array(Vec::new())),
        );
        fields.insert(
            "tests_run".to_string(),
            ConfidentValue::deterministic(Value::Number(0.0)),
        );
        fields.insert(
            "tests_passed".to_string(),
            ConfidentValue::deterministic(Value::Number(0.0)),
        );
        fields.insert(
            "cost_usd".to_string(),
            ConfidentValue::deterministic(Value::Number(0.0)),
        );
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Number(0.0)),
        );
        fields.insert(
            "approval_needed".to_string(),
            ConfidentValue::deterministic(Value::Bool(false)),
        );
        fields.insert(
            "metadata".to_string(),
            ConfidentValue::deterministic(Value::Record(HashMap::new())),
        );
        fields
    }

    /// Create an AgentResult from adapter output, merging with defaults and syncing confidence.
    pub fn from_agent_result(fields: HashMap<String, ConfidentValue>) -> Self {
        let mut result_fields = Self::default_agent_result_fields();
        for (k, v) in fields {
            result_fields.insert(k, v);
        }
        // Sync wrapper confidence from the confidence field
        let conf = result_fields
            .get("confidence")
            .and_then(|cv| match &cv.value {
                Value::Number(n) => Some(*n as f32),
                _ => None,
            })
            .unwrap_or(0.0);
        let conf = clamp_confidence(conf);
        Self {
            value: Value::Record(result_fields),
            confidence: conf,
            source: ConfidenceSource::Derived(conf),
        }
    }

    /// Create from external skill invocation — never deterministic (Principle I).
    /// Capped at 0.99 because external systems are oracles.
    pub fn from_skill(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence).min(0.99);
        Self {
            value,
            confidence,
            source: ConfidenceSource::SkillInvocation(confidence),
        }
    }

    /// Create from a failed skill invocation (#375). Produces a zero-confidence
    /// value carrying the error text so `when sure / else` routes the failure
    /// through `else` — matching how `reason`/`classify` surface weak LLM
    /// outcomes instead of crashing the handler.
    pub fn from_skill_error(message: impl Into<String>) -> Self {
        Self {
            value: Value::Text(message.into()),
            confidence: 0.0,
            source: ConfidenceSource::SkillInvocation(0.0),
        }
    }

    /// Create from a failed filesystem read (#380). `file.read` never raises
    /// a RuntimeError on missing/unreadable paths — it returns a zero-
    /// confidence Text carrying the OS error so callers route the failure
    /// through `when sure / else`, matching the `skill.*` contract (#375).
    pub fn from_io_error(message: impl Into<String>) -> Self {
        Self {
            value: Value::Text(message.into()),
            confidence: 0.0,
            source: ConfidenceSource::ExecResult(0.0),
        }
    }

    /// Create from a structured-parse failure (#380). `toml.parse` /
    /// `json.parse` surface malformed input, shape mismatches, or unknown
    /// schemas as zero-confidence Text so the same `when sure / else`
    /// pattern handles them.
    pub fn from_parse_error(message: impl Into<String>) -> Self {
        Self {
            value: Value::Text(message.into()),
            confidence: 0.0,
            source: ConfidenceSource::Derived(0.0),
        }
    }
}

// ── Tests ───────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn text_val(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    // -- sure() boundary tests --

    #[test]
    fn sure_at_0_79_is_false() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.79);
        assert!(!cv.sure());
    }

    #[test]
    fn sure_at_0_8_is_true() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.8);
        assert!(cv.sure());
    }

    #[test]
    fn sure_at_1_0_is_true() {
        let cv = ConfidentValue::deterministic(text_val("x"));
        assert!(cv.sure());
    }

    // -- sure_above() --

    #[test]
    fn sure_above_custom_threshold() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.94);
        assert!(!cv.sure_above(0.95));

        let cv = ConfidentValue::from_llm(text_val("x"), 0.95);
        assert!(cv.sure_above(0.95));
    }

    // -- unsure() range --

    #[test]
    fn unsure_below_0_5_is_false() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.49);
        assert!(!cv.unsure());
    }

    #[test]
    fn unsure_at_0_5_is_true() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.5);
        assert!(cv.unsure());
    }

    #[test]
    fn unsure_at_0_79_is_true() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.79);
        assert!(cv.unsure());
    }

    #[test]
    fn unsure_at_0_8_is_false() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.8);
        assert!(!cv.unsure());
    }

    // -- unreliable() --

    #[test]
    fn unreliable_at_0_5_is_false() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.5);
        assert!(!cv.unreliable());
    }

    #[test]
    fn unreliable_at_0_49_is_true() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.49);
        assert!(cv.unreliable());
    }

    #[test]
    fn unreliable_at_0_is_true() {
        let cv = ConfidentValue::from_llm(text_val("x"), 0.0);
        assert!(cv.unreliable());
    }

    // -- conflicted() --

    #[test]
    fn conflicted_only_for_consensus_below_0_6() {
        // ConsensusAgreement with agreement < 0.6 → conflicted
        let cv = ConfidentValue::from_consensus(text_val("x"), 0.59);
        assert!(cv.conflicted());

        // ConsensusAgreement with agreement >= 0.6 → not conflicted
        let cv = ConfidentValue::from_consensus(text_val("x"), 0.6);
        assert!(!cv.conflicted());

        // LLMDirect with low confidence → NOT conflicted (wrong source)
        let cv = ConfidentValue::from_llm(text_val("x"), 0.3);
        assert!(!cv.conflicted());

        // Deterministic → NOT conflicted
        let cv = ConfidentValue::deterministic(text_val("x"));
        assert!(!cv.conflicted());
    }

    // -- deterministic constructor --

    #[test]
    fn deterministic_has_confidence_1() {
        let cv = ConfidentValue::deterministic(Value::Number(42.0));
        assert_eq!(cv.confidence, 1.0);
        assert_eq!(cv.source, ConfidenceSource::Deterministic);
    }

    // -- clamping --

    #[test]
    fn confidence_clamped_to_0_1() {
        let cv = ConfidentValue::from_llm(text_val("x"), 1.5);
        assert_eq!(cv.confidence, 1.0);

        let cv = ConfidentValue::from_llm(text_val("x"), -0.3);
        assert_eq!(cv.confidence, 0.0);

        let cv = ConfidentValue::from_consensus(text_val("x"), 2.0);
        assert_eq!(cv.confidence, 1.0);

        let cv = ConfidentValue::derived(text_val("x"), -1.0);
        assert_eq!(cv.confidence, 0.0);
    }

    // -- nested values --

    #[test]
    fn list_contains_confident_values() {
        let list = Value::List(vec![
            ConfidentValue::deterministic(Value::Number(1.0)),
            ConfidentValue::from_llm(Value::Number(2.0), 0.7),
        ]);
        let cv = ConfidentValue::deterministic(list);
        if let Value::List(items) = &cv.value {
            assert_eq!(items.len(), 2);
            assert!(items[0].sure());
            assert!(items[1].unsure());
        } else {
            panic!("expected List");
        }
    }

    #[test]
    fn record_contains_confident_values() {
        let mut fields = HashMap::new();
        fields.insert(
            "name".to_string(),
            ConfidentValue::from_llm(Value::Text("Alice".to_string()), 0.9),
        );
        let cv = ConfidentValue::deterministic(Value::Record(fields));
        if let Value::Record(f) = &cv.value {
            assert!(f["name"].sure());
        } else {
            panic!("expected Record");
        }
    }

    #[test]
    fn array_contains_confident_values() {
        let arr = Value::Array(vec![
            ConfidentValue::from_llm(Value::Text("X".to_string()), 0.85),
            ConfidentValue::from_llm(Value::Text("O".to_string()), 0.4),
        ]);
        let cv = ConfidentValue::deterministic(arr);
        if let Value::Array(items) = &cv.value {
            assert!(items[0].sure());
            assert!(items[1].unreliable());
        } else {
            panic!("expected Array");
        }
    }

    // -- display --

    #[test]
    fn display_values() {
        assert_eq!(format!("{}", Value::Text("hello".into())), "hello");
        assert_eq!(format!("{}", Value::Number(3.15)), "3.15");
        assert_eq!(format!("{}", Value::Bool(true)), "true");
        assert_eq!(format!("{}", Value::Unit), "()");
    }

    // -- exec constructors (issue #40) --

    #[test]
    fn from_exec_caps_at_0_95() {
        let cv = ConfidentValue::from_exec(text_val("output"), 1.0);
        assert_eq!(cv.confidence, 0.95);
        assert!(matches!(cv.source, ConfidenceSource::ExecResult(0.95)));
    }

    #[test]
    fn from_exec_success_confidence() {
        let cv = ConfidentValue::from_exec(text_val("ok"), 0.9);
        assert_eq!(cv.confidence, 0.9);
        assert!(cv.sure());
    }

    #[test]
    fn from_exec_failure_confidence() {
        let cv = ConfidentValue::from_exec(text_val("error"), 0.3);
        assert_eq!(cv.confidence, 0.3);
        assert!(cv.unreliable());
    }

    #[test]
    fn from_skill_caps_at_0_99() {
        let cv = ConfidentValue::from_skill(text_val("result"), 1.0);
        assert_eq!(cv.confidence, 0.99);
        assert!(matches!(cv.source, ConfidenceSource::SkillInvocation(0.99)));
    }

    #[test]
    fn from_skill_preserves_confidence() {
        let cv = ConfidentValue::from_skill(text_val("result"), 0.85);
        assert_eq!(cv.confidence, 0.85);
        assert!(cv.sure());
    }

    // ── AgentResult tests ──────────────────────────────────────

    #[test]
    fn default_agent_result_has_all_fields() {
        let cv = ConfidentValue::default_agent_result();
        if let Value::Record(fields) = &cv.value {
            assert_eq!(fields.len(), 9);
            assert!(fields.contains_key("plan"));
            assert!(fields.contains_key("patch_summary"));
            assert!(fields.contains_key("files_changed"));
            assert!(fields.contains_key("tests_run"));
            assert!(fields.contains_key("tests_passed"));
            assert!(fields.contains_key("cost_usd"));
            assert!(fields.contains_key("confidence"));
            assert!(fields.contains_key("approval_needed"));
            assert!(fields.contains_key("metadata"));
        } else {
            panic!("expected Record");
        }
    }

    #[test]
    fn default_agent_result_confidence_zero() {
        let cv = ConfidentValue::default_agent_result();
        assert_eq!(cv.confidence, 0.0);
    }

    #[test]
    fn default_agent_result_field_defaults() {
        let cv = ConfidentValue::default_agent_result();
        if let Value::Record(fields) = &cv.value {
            assert!(matches!(&fields["plan"].value, Value::Text(s) if s.is_empty()));
            assert!(matches!(&fields["tests_run"].value, Value::Number(n) if *n == 0.0));
            assert!(matches!(
                &fields["approval_needed"].value,
                Value::Bool(false)
            ));
            assert!(matches!(&fields["files_changed"].value, Value::Array(v) if v.is_empty()));
            assert!(matches!(&fields["metadata"].value, Value::Record(m) if m.is_empty()));
        } else {
            panic!("expected Record");
        }
    }

    #[test]
    fn from_agent_result_syncs_confidence() {
        let mut fields = HashMap::new();
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Number(0.85)),
        );
        let cv = ConfidentValue::from_agent_result(fields);
        assert_eq!(cv.confidence, 0.85);
        assert!(cv.sure());
    }

    #[test]
    fn from_agent_result_merges_with_defaults() {
        let mut fields = HashMap::new();
        fields.insert(
            "plan".to_string(),
            ConfidentValue::deterministic(Value::Text("fix bug".to_string())),
        );
        let cv = ConfidentValue::from_agent_result(fields);
        if let Value::Record(f) = &cv.value {
            assert_eq!(f.len(), 9);
            assert!(matches!(&f["plan"].value, Value::Text(s) if s == "fix bug"));
            // Unspecified fields should be defaults
            assert!(matches!(&f["tests_run"].value, Value::Number(n) if *n == 0.0));
        } else {
            panic!("expected Record");
        }
    }
}
