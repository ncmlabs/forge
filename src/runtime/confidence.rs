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
    /// `None` is unknown: no number was measured or set for this value.
    pub confidence: Option<f32>,
    pub source: ConfidenceSource,
}

/// Combine two confidences: `Some(0.0)` wins, then `None`, then the smaller
/// number. Every derived value is built through this so unknown never
/// becomes a number (#814).
pub fn combine_confidence(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    if a == Some(0.0) || b == Some(0.0) {
        return Some(0.0);
    }
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        _ => None,
    }
}

/// Lowest confidence among `values`; `Some(1.0)` when there are none (#827).
/// Unknown wins over any number except `Some(0.0)`, via `combine_confidence`.
pub(crate) fn min_confidence<'a>(
    values: impl IntoIterator<Item = &'a ConfidentValue>,
) -> Option<f32> {
    values
        .into_iter()
        .map(|value| value.confidence)
        .fold(Some(1.0), combine_confidence)
}

/// Order confidences for picking a best value: a known confidence always
/// goes before unknown; known values compare by number.
pub fn compare_confidence(a: Option<f32>, b: Option<f32>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

// ── Predicates ──────────────────────────────────────────────

impl ConfidentValue {
    /// Lower this value, and every value nested in lists, arrays and records,
    /// to at most `max` (#827). Values already at or below `max` keep their
    /// confidence and source. A `max` of `1.0` or more returns the value
    /// unchanged without walking it; an unknown `max` makes every value
    /// unknown, and unknown values stay unknown (#814).
    pub fn capped(mut self, max: Option<f32>) -> Self {
        if matches!(max, Some(m) if m >= 1.0) {
            return self;
        }
        fn lower(value: &mut ConfidentValue, max: Option<f32>) {
            let next = combine_confidence(value.confidence, max);
            if next != value.confidence {
                value.source = match next {
                    Some(c) => ConfidenceSource::Derived(c),
                    None => ConfidenceSource::Unknown,
                };
                value.confidence = next;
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
        matches!(self.confidence, Some(c) if c >= 0.8)
    }

    /// Confidence >= custom threshold
    pub fn sure_above(&self, threshold: f32) -> bool {
        matches!(self.confidence, Some(c) if c >= threshold)
    }

    /// Medium confidence: 0.5 <= c < 0.8
    pub fn unsure(&self) -> bool {
        matches!(self.confidence, Some(c) if (0.5..0.8).contains(&c))
    }

    /// Low confidence: < 0.5
    pub fn unreliable(&self) -> bool {
        matches!(self.confidence, Some(c) if c < 0.5)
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
            confidence: Some(1.0),
            source: ConfidenceSource::Deterministic,
        }
    }

    /// Create from LLM output with a confidence score.
    pub fn from_llm(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence);
        Self {
            value,
            confidence: Some(confidence),
            source: ConfidenceSource::LLMDirect(confidence),
        }
    }

    /// Create from consensus of multiple agents.
    pub fn from_consensus(value: Value, agreement: f32) -> Self {
        let agreement = clamp_confidence(agreement);
        Self {
            value,
            confidence: Some(agreement),
            source: ConfidenceSource::ConsensusAgreement(agreement),
        }
    }

    /// Derive confidence from an upstream value (propagation).
    /// `None` upstream stays unknown.
    pub fn derived(value: Value, upstream_confidence: Option<f32>) -> Self {
        let confidence = upstream_confidence.map(clamp_confidence);
        Self {
            value,
            confidence,
            source: match confidence {
                Some(c) => ConfidenceSource::Derived(c),
                None => ConfidenceSource::Unknown,
            },
        }
    }

    /// Build a derived value from the lowest confidence of what it used (#851).
    pub fn combined(value: Value, confidence: Option<f32>) -> Self {
        // 1.0 stays Deterministic so all-sure inputs keep their source.
        if matches!(confidence, Some(c) if c >= 1.0) {
            Self::deterministic(value)
        } else {
            Self::derived(value, confidence)
        }
    }

    /// Create a value whose confidence is unknown (#814).
    pub fn unknown(value: Value) -> Self {
        Self {
            value,
            confidence: None,
            source: ConfidenceSource::Unknown,
        }
    }

    /// Create from CLI exec result — never deterministic (Principle I).
    /// Exit code 0 → 0.9 confidence, non-zero → 0.3.
    pub fn from_exec(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence).min(0.95);
        Self {
            value,
            confidence: Some(confidence),
            source: ConfidenceSource::ExecResult(confidence),
        }
    }

    /// Create a default AgentResult with all fields at zero/empty values.
    pub fn default_agent_result() -> Self {
        let fields = Self::default_agent_result_fields();
        Self {
            value: Value::Record(fields),
            confidence: Some(0.0),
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
        // Sync wrapper confidence from the confidence field. A field whose
        // own confidence is unknown makes the wrapper unknown (#814); any
        // other non-number field keeps the old 0.0.
        let conf = match result_fields.get("confidence") {
            None => Some(0.0),
            Some(cv) if cv.confidence.is_none() => None,
            Some(cv) => Some(match &cv.value {
                Value::Number(n) => clamp_confidence(*n as f32),
                _ => 0.0,
            }),
        };
        Self {
            value: Value::Record(result_fields),
            confidence: conf,
            source: match conf {
                Some(c) => ConfidenceSource::Derived(c),
                None => ConfidenceSource::Unknown,
            },
        }
    }

    /// Rebuild an AgentResult from `fields` after a caller changed them (#814).
    /// An unknown incoming confidence stays unknown: the wrapper stays unknown
    /// and a missing `confidence` field becomes unknown `Unit`, while a number
    /// already in the record stays there as data. A known incoming confidence
    /// returns `from_agent_result(fields)` unchanged.
    pub fn from_agent_result_keeping_unknown(
        mut fields: HashMap<String, ConfidentValue>,
        incoming_confidence: Option<f32>,
    ) -> Self {
        if incoming_confidence.is_some() {
            return Self::from_agent_result(fields);
        }
        if !fields.contains_key("confidence") {
            fields.insert(
                "confidence".to_string(),
                ConfidentValue::unknown(Value::Unit),
            );
        }
        let mut result = Self::from_agent_result(fields);
        result.confidence = None;
        result.source = ConfidenceSource::Unknown;
        result
    }

    /// Create from external skill invocation — never deterministic (Principle I).
    /// Capped at 0.99 because external systems are oracles.
    pub fn from_skill(value: Value, confidence: f32) -> Self {
        let confidence = clamp_confidence(confidence).min(0.99);
        Self {
            value,
            confidence: Some(confidence),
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
            confidence: Some(0.0),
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
            confidence: Some(0.0),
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
            confidence: Some(0.0),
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
        assert_eq!(cv.confidence, Some(1.0));
        assert_eq!(cv.source, ConfidenceSource::Deterministic);
    }

    // -- clamping --

    #[test]
    fn confidence_clamped_to_0_1() {
        let cv = ConfidentValue::from_llm(text_val("x"), 1.5);
        assert_eq!(cv.confidence, Some(1.0));

        let cv = ConfidentValue::from_llm(text_val("x"), -0.3);
        assert_eq!(cv.confidence, Some(0.0));

        let cv = ConfidentValue::from_consensus(text_val("x"), 2.0);
        assert_eq!(cv.confidence, Some(1.0));

        let cv = ConfidentValue::derived(text_val("x"), Some(-1.0));
        assert_eq!(cv.confidence, Some(0.0));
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
        assert_eq!(cv.confidence, Some(0.95));
        assert!(matches!(cv.source, ConfidenceSource::ExecResult(0.95)));
    }

    #[test]
    fn from_exec_success_confidence() {
        let cv = ConfidentValue::from_exec(text_val("ok"), 0.9);
        assert_eq!(cv.confidence, Some(0.9));
        assert!(cv.sure());
    }

    #[test]
    fn from_exec_failure_confidence() {
        let cv = ConfidentValue::from_exec(text_val("error"), 0.3);
        assert_eq!(cv.confidence, Some(0.3));
        assert!(cv.unreliable());
    }

    #[test]
    fn from_skill_caps_at_0_99() {
        let cv = ConfidentValue::from_skill(text_val("result"), 1.0);
        assert_eq!(cv.confidence, Some(0.99));
        assert!(matches!(cv.source, ConfidenceSource::SkillInvocation(0.99)));
    }

    #[test]
    fn from_skill_preserves_confidence() {
        let cv = ConfidentValue::from_skill(text_val("result"), 0.85);
        assert_eq!(cv.confidence, Some(0.85));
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
        assert_eq!(cv.confidence, Some(0.0));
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
        assert_eq!(cv.confidence, Some(0.85));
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

    // -- unknown confidence (#814) --

    #[test]
    fn combine_confidence_all_pairs() {
        let values: [Option<f32>; 5] = [Some(0.0), Some(0.3), Some(0.7), Some(1.0), None];
        let expected: [[Option<f32>; 5]; 5] = [
            [Some(0.0), Some(0.0), Some(0.0), Some(0.0), Some(0.0)],
            [Some(0.0), Some(0.3), Some(0.3), Some(0.3), None],
            [Some(0.0), Some(0.3), Some(0.7), Some(0.7), None],
            [Some(0.0), Some(0.3), Some(0.7), Some(1.0), None],
            [Some(0.0), None, None, None, None],
        ];
        for (i, a) in values.iter().copied().enumerate() {
            for (j, b) in values.iter().copied().enumerate() {
                assert_eq!(combine_confidence(a, b), expected[i][j], "{a:?} + {b:?}");
            }
        }
    }

    #[test]
    fn unknown_matches_no_predicate() {
        let cv = ConfidentValue::unknown(text_val("x"));
        assert_eq!(cv.confidence, None);
        assert_eq!(cv.source, ConfidenceSource::Unknown);
        assert!(!cv.sure());
        assert!(!cv.sure_above(0.0));
        assert!(!cv.unsure());
        assert!(!cv.unreliable());
        assert!(!cv.conflicted());
    }

    #[test]
    fn derived_and_capped_propagate_unknown() {
        assert_eq!(
            ConfidentValue::derived(text_val("x"), None).confidence,
            None
        );
        assert_eq!(
            ConfidentValue::deterministic(text_val("x"))
                .capped(None)
                .confidence,
            None
        );
        assert_eq!(
            ConfidentValue::unknown(text_val("x"))
                .capped(Some(0.5))
                .confidence,
            None
        );
        // The >= 1.0 shortcut leaves an unknown value unknown, not 1.0.
        assert_eq!(
            ConfidentValue::unknown(text_val("x"))
                .capped(Some(1.0))
                .confidence,
            None
        );
        // Nested values are capped too, and 0.0 stays 0.0.
        let nested = ConfidentValue::deterministic(Value::Array(vec![
            ConfidentValue::unknown(text_val("a")),
            ConfidentValue::from_llm(text_val("b"), 0.0),
            ConfidentValue::from_llm(text_val("c"), 0.9),
        ]))
        .capped(Some(0.5));
        if let Value::Array(items) = &nested.value {
            assert_eq!(items[0].confidence, None);
            assert_eq!(items[1].confidence, Some(0.0));
            assert_eq!(items[2].confidence, Some(0.5));
        } else {
            panic!("expected Array");
        }
    }

    #[test]
    fn from_agent_result_non_number_confidence_is_zero() {
        let mut fields = HashMap::new();
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::deterministic(Value::Text("high".into())),
        );
        let cv = ConfidentValue::from_agent_result(fields);
        assert_eq!(cv.confidence, Some(0.0));
        assert_eq!(cv.source, ConfidenceSource::Derived(0.0));
    }

    #[test]
    fn from_agent_result_missing_confidence_is_zero() {
        let cv = ConfidentValue::from_agent_result(HashMap::new());
        assert_eq!(cv.confidence, Some(0.0));
    }

    #[test]
    fn from_agent_result_unknown_confidence_field_is_unknown() {
        let mut fields = HashMap::new();
        fields.insert(
            "confidence".to_string(),
            ConfidentValue::unknown(Value::Number(0.0)),
        );
        let cv = ConfidentValue::from_agent_result(fields);
        assert_eq!(cv.confidence, None);
        assert_eq!(cv.source, ConfidenceSource::Unknown);
        if let Value::Record(f) = &cv.value {
            assert_eq!(f["confidence"].confidence, None);
        } else {
            panic!("expected Record");
        }
    }
}
