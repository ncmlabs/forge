// FORGE agent memory model — issue #11
// HashMap-based field store with context serialization for LLM prompts.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};

use crate::ast::{FieldDef, Spanned, TypeName};
use crate::runtime::confidence::{min_confidence, ConfidentValue, Value};

/// Agent memory: typed fields initialized from the agent declaration.
#[derive(Debug, Clone)]
pub struct AgentMemory {
    fields: HashMap<String, ConfidentValue>,
}

impl AgentMemory {
    /// Initialize memory from `AgentDecl.memory` field definitions.
    /// Each field gets a type-appropriate default value.
    pub fn new(field_defs: &[Spanned<FieldDef>]) -> Self {
        let mut fields = HashMap::new();
        for fd in field_defs {
            let default = default_for_type(&fd.node.type_name.node);
            fields.insert(fd.node.name.clone(), default);
        }
        Self { fields }
    }

    /// Create empty memory (no fields).
    pub fn empty() -> Self {
        Self {
            fields: HashMap::new(),
        }
    }

    pub fn get(&self, field: &str) -> Option<&ConfidentValue> {
        self.fields.get(field)
    }

    pub fn set(&mut self, field: &str, value: ConfidentValue) {
        self.fields.insert(field.to_string(), value);
    }

    /// Produce the whole-memory record for binding as `"memory"` in the
    /// executor env. The record keeps the lowest confidence of its fields
    /// (#851); reading a field still returns that field's own confidence.
    pub fn to_record(&self) -> ConfidentValue {
        let record: HashMap<String, ConfidentValue> = self.fields.clone();
        let confidence = min_confidence(record.values());
        ConfidentValue::combined(Value::Record(record), confidence)
    }

    /// Serialize memory for LLM prompt context, respecting a rough token budget.
    /// Each ~4 characters ≈ 1 token (rough approximation).
    pub fn to_context_string(&self, budget_tokens: usize) -> String {
        let budget_chars = budget_tokens * 4;
        let mut parts: Vec<String> = Vec::new();
        let mut used = 0;

        let mut entries: Vec<(&String, &ConfidentValue)> = self.fields.iter().collect();
        entries.sort_by_key(|(name, _)| name.as_str());
        for (name, val) in entries {
            let entry = format!("{}: {}", name, val.value);
            if used + entry.len() > budget_chars && !parts.is_empty() {
                break;
            }
            used += entry.len() + 2; // +2 for separator
            parts.push(entry);
        }

        parts.join(", ")
    }

    /// Hash of current memory state for stuck detection.
    pub fn snapshot_hash(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        let mut entries: Vec<(&String, String)> = self
            .fields
            .iter()
            .map(|(k, v)| (k, format!("{}", v.value)))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            k.hash(&mut hasher);
            v.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Get all field names.
    pub fn field_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.fields.keys().map(|s| s.as_str()).collect();
        names.sort_unstable();
        names
    }

    /// Serialize all memory fields to JSON for persistent storage.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        let sorted: BTreeMap<&String, &ConfidentValue> = self.fields.iter().collect();
        serde_json::to_string(&sorted)
    }

    /// Restore memory from a JSON string. Fields present in JSON override
    /// defaults; fields declared but missing from JSON keep their defaults.
    pub fn restore_from_json(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let stored: HashMap<String, ConfidentValue> = serde_json::from_str(json)?;
        for (key, val) in stored {
            if self.fields.contains_key(&key) {
                self.fields.insert(key, val);
            }
        }
        Ok(())
    }
}

/// Produce a type-appropriate default `ConfidentValue`.
fn default_for_type(ty: &TypeName) -> ConfidentValue {
    let value = match ty {
        TypeName::Text
        | TypeName::Summary
        | TypeName::Report
        | TypeName::Classification
        | TypeName::Intent => Value::Text(String::new()),
        TypeName::Number => Value::Number(0.0),
        TypeName::Bool => Value::Bool(false),
        TypeName::Conversation => Value::List(vec![]),
        TypeName::Profile
        | TypeName::Request
        | TypeName::Response
        | TypeName::Headers
        | TypeName::Custom(_) => Value::Record(HashMap::new()),
        TypeName::Results | TypeName::SearchResults => Value::List(vec![]),
        TypeName::Failure => Value::Text(String::new()),
        TypeName::AgentResult => {
            return ConfidentValue::default_agent_result();
        }
        TypeName::Array(inner, size) => {
            let len = size.unwrap_or(0);
            let element_default = default_for_type(inner);
            Value::Array(vec![element_default; len])
        }
    };
    ConfidentValue::deterministic(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Span, Spanned};

    fn spanned<T>(node: T) -> Spanned<T> {
        Spanned::new(node, Span { start: 0, end: 0 })
    }

    fn text_field(name: &str) -> Spanned<FieldDef> {
        spanned(FieldDef {
            name: name.to_string(),
            type_name: spanned(TypeName::Text),
        })
    }

    fn number_field(name: &str) -> Spanned<FieldDef> {
        spanned(FieldDef {
            name: name.to_string(),
            type_name: spanned(TypeName::Number),
        })
    }

    #[test]
    fn memory_init_defaults() {
        let fields = vec![text_field("topic"), number_field("count")];
        let mem = AgentMemory::new(&fields);
        assert!(matches!(mem.get("topic").unwrap().value, Value::Text(ref s) if s.is_empty()));
        assert!(matches!(mem.get("count").unwrap().value, Value::Number(n) if n == 0.0));
    }

    #[test]
    fn memory_get_set_roundtrip() {
        let fields = vec![text_field("name")];
        let mut mem = AgentMemory::new(&fields);
        mem.set(
            "name",
            ConfidentValue::deterministic(Value::Text("Alice".into())),
        );
        assert!(matches!(mem.get("name").unwrap().value, Value::Text(ref s) if s == "Alice"));
    }

    #[test]
    fn memory_to_record() {
        let fields = vec![text_field("topic"), number_field("count")];
        let mut mem = AgentMemory::new(&fields);
        mem.set(
            "topic",
            ConfidentValue::deterministic(Value::Text("billing".into())),
        );
        mem.set("count", ConfidentValue::deterministic(Value::Number(3.0)));
        let rec = mem.to_record();
        assert_eq!(rec.confidence, Some(1.0));
        assert_eq!(rec.source, crate::types::ConfidenceSource::Deterministic);
        let Value::Record(map) = rec.value else {
            panic!("expected Record");
        };
        assert!(matches!(map["topic"].value, Value::Text(ref s) if s == "billing"));
        assert!(matches!(map["count"].value, Value::Number(n) if n == 3.0));
    }

    #[test]
    fn memory_context_string_budget() {
        let fields = vec![text_field("a"), text_field("b")];
        let mut mem = AgentMemory::new(&fields);
        mem.set(
            "a",
            ConfidentValue::deterministic(Value::Text("hello".into())),
        );
        mem.set(
            "b",
            ConfidentValue::deterministic(Value::Text("world".into())),
        );
        // Very small budget — should include at least one field
        let ctx = mem.to_context_string(5);
        assert!(!ctx.is_empty());
    }

    #[test]
    fn memory_snapshot_hash_changes() {
        let fields = vec![number_field("count")];
        let mut mem = AgentMemory::new(&fields);
        let h1 = mem.snapshot_hash();
        mem.set("count", ConfidentValue::deterministic(Value::Number(1.0)));
        let h2 = mem.snapshot_hash();
        assert_ne!(h1, h2);
    }

    #[test]
    fn memory_snapshot_hash_stable() {
        let fields = vec![number_field("count")];
        let mem = AgentMemory::new(&fields);
        assert_eq!(mem.snapshot_hash(), mem.snapshot_hash());
    }

    #[test]
    fn memory_json_roundtrip() {
        let fields = vec![text_field("name"), number_field("count")];
        let mut mem = AgentMemory::new(&fields);
        mem.set(
            "name",
            ConfidentValue::deterministic(Value::Text("Alice".into())),
        );
        mem.set("count", ConfidentValue::deterministic(Value::Number(42.0)));

        let json = mem.to_json().unwrap();

        // Restore into a fresh memory with the same schema
        let mut mem2 = AgentMemory::new(&fields);
        mem2.restore_from_json(&json).unwrap();

        assert!(matches!(mem2.get("name").unwrap().value, Value::Text(ref s) if s == "Alice"));
        assert!(matches!(mem2.get("count").unwrap().value, Value::Number(n) if n == 42.0));
    }

    #[test]
    fn memory_unknown_confidence_survives_save_and_load() {
        let fields = vec![text_field("name")];
        let mut mem = AgentMemory::new(&fields);
        mem.set("name", ConfidentValue::unknown(Value::Text("Alice".into())));
        let json = mem.to_json().unwrap();
        assert!(json.contains("\"confidence\":null"), "{json}");
        let mut mem2 = AgentMemory::new(&fields);
        mem2.restore_from_json(&json).unwrap();
        let restored = mem2.get("name").unwrap();
        assert_eq!(restored.confidence, None);
        assert_eq!(restored.source, crate::types::ConfidenceSource::Unknown);
        assert!(matches!(&restored.value, Value::Text(s) if s == "Alice"));
    }

    #[test]
    fn memory_restore_ignores_unknown_fields() {
        let fields = vec![text_field("name")];
        let mut mem = AgentMemory::new(&fields);
        // JSON has an extra field "age" not in the schema
        mem.restore_from_json(r#"{"name":{"value":{"Text":"Bob"},"confidence":1.0,"source":"Deterministic"},"age":{"value":{"Number":30.0},"confidence":1.0,"source":"Deterministic"}}"#).unwrap();
        assert!(matches!(mem.get("name").unwrap().value, Value::Text(ref s) if s == "Bob"));
        assert!(mem.get("age").is_none()); // unknown field not added
    }

    #[test]
    fn memory_restore_keeps_defaults_for_missing_fields() {
        let fields = vec![text_field("name"), number_field("count")];
        let mut mem = AgentMemory::new(&fields);
        // JSON only has "name", not "count"
        mem.restore_from_json(
            r#"{"name":{"value":{"Text":"Eve"},"confidence":1.0,"source":"Deterministic"}}"#,
        )
        .unwrap();
        // Base-version JSON: a numeric confidence loads as a known value.
        assert_eq!(mem.get("name").unwrap().confidence, Some(1.0));
        assert!(matches!(mem.get("name").unwrap().value, Value::Text(ref s) if s == "Eve"));
        // count should keep its default (0.0)
        assert!(matches!(mem.get("count").unwrap().value, Value::Number(n) if n == 0.0));
    }

    #[test]
    fn stored_list_loads_without_migration_and_keeps_item_confidence() {
        let fields = vec![spanned(FieldDef {
            name: "cells".to_string(),
            type_name: spanned(TypeName::Array(Box::new(TypeName::Text), None)),
        })];
        // A list stored before #851: outer confidence 1.0, one item at 0.7.
        let json = r#"{"cells":{"value":{"Array":[{"value":{"Text":"a"},"confidence":1.0,"source":"Deterministic"},{"value":{"Text":"b"},"confidence":0.7,"source":{"LLMDirect":0.7}}]},"confidence":1.0,"source":"Deterministic"}}"#;
        let mut mem = AgentMemory::new(&fields);
        mem.restore_from_json(json).unwrap();
        let cells = mem.get("cells").unwrap();
        assert_eq!(cells.confidence, Some(1.0));
        assert_eq!(cells.source, crate::types::ConfidenceSource::Deterministic);
        let Value::Array(items) = &cells.value else {
            panic!("expected Array, got {:?}", cells.value);
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].confidence, Some(1.0));
        assert_eq!(items[1].confidence, Some(0.7));
        assert_eq!(
            items[1].source,
            crate::types::ConfidenceSource::LLMDirect(0.7)
        );
    }
}
