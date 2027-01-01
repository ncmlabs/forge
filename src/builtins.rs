//! Shared built-in inventory (#885).
//!
//! `forge check` (E173) and the runtime both read this table, so a name
//! cannot be known to one side and unknown to the other.

use std::collections::{HashMap, HashSet};

use crate::types::{agent_result_fields, ForgeType};

pub struct NamespaceSpec {
    pub name: &'static str,
    pub members: &'static [&'static str],
}

/// Every built-in namespace the runtime knows, with its member functions.
pub const NAMESPACES: &[NamespaceSpec] = &[
    NamespaceSpec {
        name: "command",
        members: &["status", "output", "cancel"],
    },
    NamespaceSpec {
        name: "data",
        members: &["store", "get", "list", "delete", "embed", "search"],
    },
    NamespaceSpec {
        name: "env",
        members: &["get"],
    },
    NamespaceSpec {
        name: "file",
        members: &["read", "write"],
    },
    NamespaceSpec {
        name: "json",
        members: &["parse"],
    },
    NamespaceSpec {
        name: "knowledge",
        members: &["query", "list", "open", "supersede"],
    },
    NamespaceSpec {
        name: "llm",
        members: &["reason", "classify"],
    },
    NamespaceSpec {
        name: "proc",
        members: &["exit"],
    },
    NamespaceSpec {
        name: "session",
        members: &["status"],
    },
    NamespaceSpec {
        name: "skill",
        members: &[],
    },
    NamespaceSpec {
        name: "text",
        members: &["to_number", "replace", "short_id"],
    },
    NamespaceSpec {
        name: "toml",
        members: &["parse"],
    },
    NamespaceSpec {
        name: "web",
        members: &["fetch", "post"],
    },
];

pub fn namespace(name: &str) -> Option<&'static NamespaceSpec> {
    NAMESPACES.iter().find(|spec| spec.name == name)
}

/// Whether `ns.member` is a member the runtime represents as a call.
pub fn namespace_has_member(ns: &str, member: &str) -> bool {
    namespace(ns).is_some_and(|spec| spec.members.contains(&member))
}

/// How a call `ns.member(...)` with an identifier receiver resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceCall {
    /// The namespace has this member: the built-in function runs, even when
    /// a local value has the namespace's name.
    Builtin,
    /// The namespace does not have this member and a local value named `ns`
    /// exists: the call is a method on that value.
    LocalValue,
    /// The namespace does not have this member and no local value exists.
    Unknown,
    /// `skill` members are resolved from the project manifest, so the table
    /// cannot reject the name.
    Dynamic,
}

/// Decide how `ns.member(...)` resolves when `ns` names a built-in
/// namespace and `has_local` says whether a local value named `ns` exists.
/// `None` when `ns` is not a built-in namespace.
pub fn namespace_call(ns: &str, member: &str, has_local: bool) -> Option<NamespaceCall> {
    let spec = namespace(ns)?;
    if spec.members.contains(&member) {
        Some(NamespaceCall::Builtin)
    } else if has_local {
        Some(NamespaceCall::LocalValue)
    } else if spec.name == "skill" {
        Some(NamespaceCall::Dynamic)
    } else {
        Some(NamespaceCall::Unknown)
    }
}

/// Receiver kinds a value method or property applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverKind {
    /// Handled by the runtime on every value (for example `contains`, which
    /// returns false on non-collections).
    Any,
    Text,
    /// Arrays and lists.
    Array,
}

pub struct MemberSpec {
    pub name: &'static str,
    pub receivers: &'static [ReceiverKind],
}

/// Value methods the runtime dispatches on an evaluated receiver.
pub const VALUE_METHODS: &[MemberSpec] = &[
    MemberSpec {
        name: "len",
        receivers: &[ReceiverKind::Text, ReceiverKind::Array],
    },
    MemberSpec {
        name: "count",
        receivers: &[ReceiverKind::Text, ReceiverKind::Array],
    },
    MemberSpec {
        name: "contains",
        receivers: &[ReceiverKind::Any],
    },
    MemberSpec {
        name: "any",
        receivers: &[ReceiverKind::Any],
    },
    MemberSpec {
        name: "all_same",
        receivers: &[ReceiverKind::Any],
    },
    MemberSpec {
        name: "first",
        receivers: &[ReceiverKind::Array],
    },
    MemberSpec {
        name: "none",
        receivers: &[ReceiverKind::Any],
    },
    MemberSpec {
        name: "lower",
        receivers: &[ReceiverKind::Text],
    },
    MemberSpec {
        name: "upper",
        receivers: &[ReceiverKind::Text],
    },
    MemberSpec {
        name: "trim",
        receivers: &[ReceiverKind::Text],
    },
    MemberSpec {
        name: "split",
        receivers: &[ReceiverKind::Text],
    },
    MemberSpec {
        name: "join",
        receivers: &[ReceiverKind::Array],
    },
];

/// Value properties the runtime dispatches on an evaluated receiver.
pub const VALUE_PROPERTIES: &[MemberSpec] = &[
    MemberSpec {
        name: "len",
        receivers: &[ReceiverKind::Text, ReceiverKind::Array],
    },
    MemberSpec {
        name: "length",
        receivers: &[ReceiverKind::Text, ReceiverKind::Array],
    },
    MemberSpec {
        name: "count",
        receivers: &[ReceiverKind::Array],
    },
    MemberSpec {
        name: "first",
        receivers: &[ReceiverKind::Array],
    },
    MemberSpec {
        name: "all_same",
        receivers: &[ReceiverKind::Array],
    },
];

/// Methods a declared pool accepts (dispatched before value methods).
pub const POOL_METHODS: &[&str] = &["send"];

pub fn value_method(name: &str) -> Option<&'static MemberSpec> {
    VALUE_METHODS.iter().find(|spec| spec.name == name)
}

pub fn value_property(name: &str) -> Option<&'static MemberSpec> {
    VALUE_PROPERTIES.iter().find(|spec| spec.name == name)
}

pub fn is_value_method(name: &str) -> bool {
    value_method(name).is_some()
}

/// A method the runtime accepts on any value.
pub fn method_accepts_any_value(name: &str) -> bool {
    value_method(name).is_some_and(|spec| spec.receivers.contains(&ReceiverKind::Any))
}

/// Whether a method is in the table for a known receiver kind.
pub fn method_allowed(receiver: ReceiverKind, name: &str) -> bool {
    value_method(name).is_some_and(|spec| {
        spec.receivers.contains(&ReceiverKind::Any) || spec.receivers.contains(&receiver)
    })
}

/// Whether a property is in the table for a known receiver kind.
pub fn property_allowed(receiver: ReceiverKind, name: &str) -> bool {
    value_property(name).is_some_and(|spec| spec.receivers.contains(&receiver))
}

pub fn is_array_property(name: &str) -> bool {
    property_allowed(ReceiverKind::Array, name)
}

pub fn is_text_property(name: &str) -> bool {
    property_allowed(ReceiverKind::Text, name)
}

/// Record fields the runtime publishes on built-in records: AgentResult and
/// verification metadata, command and session results, `find` instances,
/// `data.search` items, `search` results, `knowledge.list` references and
/// constructor wrappers.
pub const RUNTIME_RECORD_FIELDS: &[&str] = &[
    "plan",
    "patch_summary",
    "files_changed",
    "tests_run",
    "tests_passed",
    "cost_usd",
    "confidence",
    "approval_needed",
    "metadata",
    "verification",
    "status",
    "claims",
    "evidence",
    "contradictions",
    "risk_class",
    "kind",
    "description",
    "stdout",
    "stderr",
    "exit_code",
    "success",
    "complete",
    "started_at",
    "updated_at",
    "error",
    "id",
    "name",
    "alias",
    "lifecycle",
    "content",
    "score",
    "title",
    "url",
    "snippet",
    "source",
    "created_at",
    "tokens",
    "_type",
    "_value",
];

/// How a method is written in help text.
pub fn method_syntax(name: &str) -> &'static str {
    match name {
        "contains" | "any" | "none" | "split" | "join" => "(...)",
        _ => "()",
    }
}

/// Result type of a callable built-in namespace member, when known.
pub fn namespace_result_type(ns: &str, member: &str) -> Option<ForgeType> {
    use ForgeType::*;
    Some(match (ns, member) {
        ("text", "to_number") => Number,
        ("text", "replace" | "short_id")
        | ("file", "read" | "write")
        | ("web", "fetch" | "post")
        | ("env", "get")
        | ("data", "get" | "embed")
        | ("knowledge", "query" | "open" | "supersede") => Text,
        ("data", "store" | "delete") => Unit,
        ("data", "list") => Array(Box::new(Text), None),
        ("data", "search") => Array(Box::new(Named("SearchItem".to_string())), None),
        ("knowledge", "list") => Array(Box::new(Named("KnowledgeRef".to_string())), None),
        _ => return None,
    })
}

/// Whether a type has a fixed set of members the checker can validate.
pub fn is_known_value_type(
    ty: &ForgeType,
    type_fields: &HashMap<String, HashMap<String, ForgeType>>,
) -> bool {
    match ty {
        ForgeType::Text
        | ForgeType::Number
        | ForgeType::Bool
        | ForgeType::Unit
        | ForgeType::Embedding
        | ForgeType::Duration
        | ForgeType::AgentResult
        | ForgeType::Array(..) => true,
        ForgeType::Named(name) => type_fields.contains_key(name),
        _ => false,
    }
}

/// Whether a known value type accepts a method or property of this name.
pub fn member_allowed(
    ty: &ForgeType,
    name: &str,
    is_method: bool,
    type_fields: &HashMap<String, HashMap<String, ForgeType>>,
) -> bool {
    if is_method {
        match ty {
            ForgeType::Text => method_allowed(ReceiverKind::Text, name),
            ForgeType::Array(..) => method_allowed(ReceiverKind::Array, name),
            _ => method_accepts_any_value(name),
        }
    } else {
        match ty {
            ForgeType::Text => property_allowed(ReceiverKind::Text, name),
            ForgeType::Array(..) => property_allowed(ReceiverKind::Array, name),
            ForgeType::AgentResult => agent_result_fields()
                .iter()
                .any(|(field, _)| *field == name),
            ForgeType::Named(type_name) => type_fields
                .get(type_name)
                .is_some_and(|fields| fields.contains_key(name)),
            _ => false,
        }
    }
}

/// Every member name a value of `ty` (or any value, when `None`) can have.
pub fn member_options(
    ty: Option<&ForgeType>,
    type_fields: &HashMap<String, HashMap<String, ForgeType>>,
    global_fields: &HashSet<String>,
) -> Vec<(String, &'static str)> {
    let property = |name: &str| (name.to_string(), "");
    let mut out: Vec<(String, &'static str)> = VALUE_METHODS
        .iter()
        .filter(|spec| ty.is_none_or(|ty| member_allowed(ty, spec.name, true, type_fields)))
        .map(|spec| (spec.name.to_string(), method_syntax(spec.name)))
        .collect();
    match ty {
        None => {
            out.extend(VALUE_PROPERTIES.iter().map(|spec| property(spec.name)));
            out.extend(
                POOL_METHODS
                    .iter()
                    .map(|name| ((*name).to_string(), "(...)")),
            );
            out.extend(RUNTIME_RECORD_FIELDS.iter().map(|name| property(name)));
            out.extend(global_fields.iter().map(|name| property(name)));
        }
        Some(ty) => {
            out.extend(
                VALUE_PROPERTIES
                    .iter()
                    .filter(|spec| member_allowed(ty, spec.name, false, type_fields))
                    .map(|spec| property(spec.name)),
            );
            match ty {
                ForgeType::AgentResult => {
                    out.extend(
                        agent_result_fields()
                            .into_iter()
                            .map(|(name, _)| property(name)),
                    );
                }
                ForgeType::Named(name) => {
                    if let Some(fields) = type_fields.get(name) {
                        out.extend(fields.keys().map(|name| property(name)));
                    }
                }
                _ => {}
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Available member options for help text, with method syntax.
pub fn format_member_options(options: &[(String, &'static str)]) -> String {
    options
        .iter()
        .map(|(base, suffix)| format!("{base}{suffix}"))
        .collect::<Vec<_>>()
        .join(", ")
}
