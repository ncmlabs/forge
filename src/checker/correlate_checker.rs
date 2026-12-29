// FORGE correlate checker — issue #334
// Compile-time invariants for the `correlate on Event.field` block.
// Runtime wiring lives in CorrelationDriver (src/runtime/correlation_driver.rs).

use std::collections::{HashMap, HashSet};

use crate::ast::{reserved_event_fields, AgentDecl, EventDecl, Program, TopLevel, TypeName};
use crate::checker::emit_checker;
use crate::diagnostic::Diagnostic;

#[derive(Debug)]
pub enum CheckError {
    /// `correlate on Event.field` references an event name that is not declared.
    CorrelateUnknownEvent {
        agent: String,
        event: String,
        span_start: usize,
        span_end: usize,
    },
    /// Correlating on a reserved warden event name.
    CorrelateReservedEvent {
        agent: String,
        event: String,
        span_start: usize,
        span_end: usize,
    },
    /// The field is not a member of the referenced event.
    CorrelateUnknownField {
        agent: String,
        event: String,
        field: String,
        span_start: usize,
        span_end: usize,
    },
    /// The field exists but is not of type `Text`.
    CorrelateFieldNotText {
        agent: String,
        event: String,
        field: String,
        actual_type: String,
        span_start: usize,
        span_end: usize,
    },
    /// The agent does not declare a `memory persistent` field with the same name
    /// and `Text` type.
    CorrelateMissingMemoryField {
        agent: String,
        field: String,
        span_start: usize,
        span_end: usize,
    },
    /// `correlate` block has no `mode:` option.
    CorrelateMissingMode {
        agent: String,
        event: String,
        field: String,
        span_start: usize,
        span_end: usize,
    },
    /// Neither `emit:` nor a paired `on <Event>` handler, in either mode.
    CorrelateWakeMissingPair {
        agent: String,
        event: String,
        field: String,
        span_start: usize,
        span_end: usize,
    },
    /// `emit:` references an event name that is not declared.
    CorrelateEmitUnknownEvent {
        agent: String,
        event: String,
        span_start: usize,
        span_end: usize,
    },
    /// The agent emits an event it does not handle.
    CorrelateEmitUnhandled {
        agent: String,
        inbound_event: String,
        field: String,
        event: String,
        span_start: usize,
        span_end: usize,
    },
    /// An emitted event declares a field the inbound event lacks or types differently.
    CorrelateEmitFieldMismatch {
        agent: String,
        emitted_event: String,
        detail: String,
        span_start: usize,
        span_end: usize,
    },
    /// Two correlate blocks in one agent share the same (event, field) pair.
    CorrelateDuplicate {
        agent: String,
        event: String,
        field: String,
        span_start: usize,
        span_end: usize,
    },
    /// Same option (mode/emit) specified twice in one block.
    CorrelateDuplicateOption {
        agent: String,
        event: String,
        field: String,
        option: String,
        span_start: usize,
        span_end: usize,
    },
}

impl CheckError {
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        match self {
            CheckError::CorrelateReservedEvent {
                agent,
                event,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E166",
                file,
                format!(
                    "correlate block in agent `{}` references reserved warden event `{}`; warden events do not wake suspended instances",
                    agent, event
                ),
                *span_start..*span_end,
                "reserved event name",
            )
            .with_help(
                "remove the correlate block and subscribe to the event with `on`; warden events do not wake suspended instances",
            ),

            CheckError::CorrelateUnknownEvent {
                agent,
                event,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E130",
                file,
                format!(
                    "correlate block in agent `{}` references unknown event `{}`",
                    agent, event
                ),
                *span_start..*span_end,
                "no `event` declaration with this name is in scope",
            )
            .with_help("declare the event first with `event <name>` at the top level"),

            CheckError::CorrelateUnknownField {
                agent,
                event,
                field,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E131",
                file,
                format!(
                    "event `{}` has no field `{}` (required by correlate block in agent `{}`)",
                    event, field, agent
                ),
                *span_start..*span_end,
                "the correlation field must exist on the event",
            )
            .with_help("either add the field to the event, or correlate on an existing field"),

            CheckError::CorrelateFieldNotText {
                agent,
                event,
                field,
                actual_type,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E132",
                file,
                format!(
                    "correlate field `{}.{}` must be `Text` but is `{}` (in agent `{}`)",
                    event, field, actual_type, agent
                ),
                *span_start..*span_end,
                "correlation keys are compared as strings and must be Text-typed",
            )
            .with_help("change the event field to `Text`, or correlate on a different field"),

            CheckError::CorrelateMissingMemoryField {
                agent,
                field,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E133",
                file,
                format!(
                    "agent `{}` correlates on field `{}` but has no matching `memory persistent` field with type `Text`",
                    agent, field
                ),
                *span_start..*span_end,
                "the specialist needs to persist the correlation key between sessions",
            )
            .with_help(format!(
                "add `{}: Text` to the `memory persistent` block",
                field
            )),

            CheckError::CorrelateMissingMode {
                agent,
                event,
                field,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E134",
                file,
                format!(
                    "correlate block `{}.{}` in agent `{}` is missing a `mode:` clause",
                    event, field, agent
                ),
                *span_start..*span_end,
                "every correlate must declare how it routes matched events",
            )
            .with_help("add `mode: wake` (rehydrates the specialist) or `mode: spawn`"),

            CheckError::CorrelateWakeMissingPair {
                agent,
                event,
                field,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E135",
                file,
                format!(
                    "correlate `{}.{}` in agent `{}` has no `emit:` and no `on {}` handler",
                    event, field, agent, event
                ),
                *span_start..*span_end,
                "each matched event must be delivered — declare one or handle the inbound event directly",
            )
            .with_help(format!(
                "either add `emit: SomeEvent` (and an `on SomeEvent` handler) or add `on {}` to this agent",
                event
            )),

            CheckError::CorrelateEmitUnknownEvent {
                agent,
                event,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E138",
                file,
                format!(
                    "correlate block in agent `{}` emits unknown event `{}`",
                    agent, event
                ),
                *span_start..*span_end,
                "no `event` declaration with this name is in scope",
            )
            .with_help("declare the event first with `event <name>` at the top level"),

            CheckError::CorrelateEmitUnhandled {
                agent,
                inbound_event,
                field,
                event,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E135",
                file,
                format!(
                    "correlate `{}.{}` in agent `{}` emits `{}` but the agent has no `on {}` handler",
                    inbound_event, field, agent, event, event
                ),
                *span_start..*span_end,
                "the emitted event must be handled by the agent it wakes or spawns",
            )
            .with_help(format!(
                "add `on {}` to this agent so the emitted event has a handler",
                event
            )),

            CheckError::CorrelateEmitFieldMismatch {
                agent,
                emitted_event,
                detail,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E139",
                file,
                format!(
                    "correlate block in agent `{}` emits `{}`, but {}",
                    agent, emitted_event, detail
                ),
                *span_start..*span_end,
                "the emitted event receives the inbound event's fields",
            )
            .with_help(
                "align the emitted event's fields with the inbound event's fields and types",
            ),

            CheckError::CorrelateDuplicate {
                agent,
                event,
                field,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E136",
                file,
                format!(
                    "duplicate correlate block `{}.{}` in agent `{}`",
                    event, field, agent
                ),
                *span_start..*span_end,
                "a correlate block for this event/field is already declared",
            )
            .with_help("only one correlate block per (event, field) pair is allowed in a single agent"),

            CheckError::CorrelateDuplicateOption {
                agent,
                event,
                field,
                option,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E137",
                file,
                format!(
                    "duplicate `{}` option in correlate block `{}.{}` (agent `{}`)",
                    option, event, field, agent
                ),
                *span_start..*span_end,
                "this option is already specified above",
            )
            .with_help("remove the duplicate line"),
        }
    }
}

// ── Checker entry ────────────────────────────────────────────────

pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    // Collect declared events by name with their field types.
    let mut events: HashMap<String, &EventDecl> = HashMap::new();
    for item in &program.items {
        if let TopLevel::Event(ev) = &item.node {
            events.insert(ev.name.node.clone(), ev);
        }
    }

    let mut diagnostics = Vec::new();
    for item in &program.items {
        if let TopLevel::Agent(agent) = &item.node {
            let mut errors: Vec<CheckError> = Vec::new();
            check_agent(agent, &events, &mut errors);
            diagnostics.extend(errors.iter().map(|e| e.to_diagnostic(file)));
            for correlate in &agent.correlates {
                if reserved_event_fields(&correlate.node.event_type.node).is_some() {
                    continue;
                }
                if let Some(emit) = &correlate.node.emit {
                    if let Some(diag) = emit_checker::reserved_event_diagnostic(emit, file) {
                        diagnostics.push(diag);
                    }
                }
            }
        }
    }
    diagnostics
}

fn type_label(t: &TypeName) -> String {
    match t {
        TypeName::Text => "Text".into(),
        TypeName::Number => "Number".into(),
        TypeName::Bool => "Bool".into(),
        TypeName::Custom(s) => s.clone(),
        TypeName::Array(inner, Some(size)) => format!("{}[{}]", type_label(inner), size),
        TypeName::Array(inner, None) => format!("{}[]", type_label(inner)),
        other => format!("{:?}", other),
    }
}

fn is_text(t: &TypeName) -> bool {
    matches!(t, TypeName::Text)
}

fn check_agent(
    agent: &AgentDecl,
    events: &HashMap<String, &EventDecl>,
    errors: &mut Vec<CheckError>,
) {
    let agent_name = &agent.name.node;
    let handler_events: HashSet<&str> = agent
        .handlers
        .iter()
        .map(|h| h.node.event.node.as_str())
        .collect();

    // Track (event, field) for duplicate detection across blocks.
    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();

    for correlate_sp in &agent.correlates {
        let correlate = &correlate_sp.node;
        let event_name = correlate.event_type.node.as_str();
        let field_name = correlate.field_name.node.as_str();
        let block_span = correlate_sp.span;

        // 1. Duplicate options flagged by the parser.
        for dup in &correlate.duplicates {
            errors.push(CheckError::CorrelateDuplicateOption {
                agent: agent_name.clone(),
                event: event_name.to_string(),
                field: field_name.to_string(),
                option: dup.node.clone(),
                span_start: dup.span.start,
                span_end: dup.span.end,
            });
        }

        // 2. Duplicate (event, field) pair within this agent.
        let pair_key = (event_name.to_string(), field_name.to_string());
        if !seen_pairs.insert(pair_key) {
            errors.push(CheckError::CorrelateDuplicate {
                agent: agent_name.clone(),
                event: event_name.to_string(),
                field: field_name.to_string(),
                span_start: block_span.start,
                span_end: block_span.end,
            });
        }

        // 3. Event must be declared and the field must exist and be Text.
        let reserved = reserved_event_fields(event_name).is_some();
        if reserved {
            errors.push(CheckError::CorrelateReservedEvent {
                agent: agent_name.clone(),
                event: event_name.to_string(),
                span_start: correlate.event_type.span.start,
                span_end: correlate.event_type.span.end,
            });
            continue;
        }
        match events.get(event_name) {
            None => {
                errors.push(CheckError::CorrelateUnknownEvent {
                    agent: agent_name.clone(),
                    event: event_name.to_string(),
                    span_start: correlate.event_type.span.start,
                    span_end: correlate.event_type.span.end,
                });
            }
            Some(ev) => {
                let matching_field = ev
                    .fields
                    .iter()
                    .find(|f| f.node.name == field_name)
                    .map(|f| &f.node.type_name.node);
                match matching_field {
                    None => {
                        errors.push(CheckError::CorrelateUnknownField {
                            agent: agent_name.clone(),
                            event: event_name.to_string(),
                            field: field_name.to_string(),
                            span_start: correlate.field_name.span.start,
                            span_end: correlate.field_name.span.end,
                        });
                    }
                    Some(t) if !is_text(t) => {
                        errors.push(CheckError::CorrelateFieldNotText {
                            agent: agent_name.clone(),
                            event: event_name.to_string(),
                            field: field_name.to_string(),
                            actual_type: type_label(t),
                            span_start: correlate.field_name.span.start,
                            span_end: correlate.field_name.span.end,
                        });
                    }
                    Some(_) => {}
                }
            }
        }

        // 4. Agent must declare a matching `memory persistent` field with type Text.
        let mem_ok = agent.memory_persistent
            && agent
                .memory
                .iter()
                .any(|m| m.node.name == field_name && is_text(&m.node.type_name.node));
        if !mem_ok {
            errors.push(CheckError::CorrelateMissingMemoryField {
                agent: agent_name.clone(),
                field: field_name.to_string(),
                span_start: correlate.field_name.span.start,
                span_end: correlate.field_name.span.end,
            });
        }

        // 5. Required `mode:` + wake/emit coherence.
        match &correlate.mode {
            None => {
                errors.push(CheckError::CorrelateMissingMode {
                    agent: agent_name.clone(),
                    event: event_name.to_string(),
                    field: field_name.to_string(),
                    span_start: block_span.start,
                    span_end: block_span.end,
                });
            }
            Some(mode_sp) => {
                if correlate.emit.is_none() && !handler_events.contains(event_name) {
                    errors.push(CheckError::CorrelateWakeMissingPair {
                        agent: agent_name.clone(),
                        event: event_name.to_string(),
                        field: field_name.to_string(),
                        span_start: mode_sp.span.start,
                        span_end: mode_sp.span.end,
                    });
                }
            }
        }

        // 6. Emitted event: declared, handled by this agent, and carrying only
        // fields the inbound event also declares with the same type. Reserved
        // names are reported as E166 by the emit checker and nothing else.
        if let Some(emit_sp) = &correlate.emit {
            let emit_name = emit_sp.node.as_str();
            if reserved_event_fields(emit_name).is_none() {
                match events.get(emit_name) {
                    None => {
                        errors.push(CheckError::CorrelateEmitUnknownEvent {
                            agent: agent_name.clone(),
                            event: emit_name.to_string(),
                            span_start: emit_sp.span.start,
                            span_end: emit_sp.span.end,
                        });
                    }
                    Some(emit_ev) => {
                        if correlate.mode.is_some() && !handler_events.contains(emit_name) {
                            errors.push(CheckError::CorrelateEmitUnhandled {
                                agent: agent_name.clone(),
                                inbound_event: event_name.to_string(),
                                field: field_name.to_string(),
                                event: emit_name.to_string(),
                                span_start: emit_sp.span.start,
                                span_end: emit_sp.span.end,
                            });
                        }
                        if let Some(inbound_ev) = events.get(event_name) {
                            for field in &emit_ev.fields {
                                let name = field.node.name.as_str();
                                let detail = match inbound_ev
                                    .fields
                                    .iter()
                                    .find(|f| f.node.name == name)
                                {
                                    None => Some(format!(
                                        "inbound event `{}` has no field `{}`",
                                        event_name, name
                                    )),
                                    Some(inbound_field)
                                        if inbound_field.node.type_name.node
                                            != field.node.type_name.node =>
                                    {
                                        Some(format!(
                                            "inbound event `{}` has field `{}` of type `{}` but `{}` declares it as `{}`",
                                            event_name,
                                            name,
                                            type_label(&inbound_field.node.type_name.node),
                                            emit_name,
                                            type_label(&field.node.type_name.node)
                                        ))
                                    }
                                    Some(_) => None,
                                };
                                if let Some(detail) = detail {
                                    errors.push(CheckError::CorrelateEmitFieldMismatch {
                                        agent: agent_name.clone(),
                                        emitted_event: emit_name.to_string(),
                                        detail,
                                        span_start: emit_sp.span.start,
                                        span_end: emit_sp.span.end,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    #[test]
    fn correlate_emit_of_reserved_event_is_e166() {
        let src = "event WardenRestarted\n  warden_name: Text\n\nagent a\n  memory persistent\n    warden_name: Text\n  correlate on WardenRestarted.warden_name\n    mode: wake\n    emit: WardenRestarted\n  on start\n    say \"hi\"\n";
        let program = parse(src).expect("parse failed");
        let ds = check(&program, "test.forge");
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec!["E166"],
            "{ds:?}"
        );
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
    }

    #[test]
    fn undeclared_reserved_correlate_reports_only_e166() {
        for name in ["WardenRestarted", "WardenEscalated"] {
            let src = format!(
                "agent a\n  correlate on {name}.warden_name\n    mode: wake\n  on start\n    say \"hi\"\n"
            );
            let program = parse(&src).expect("parse failed");
            let ds = crate::checker::check_all(&program, "test.forge");
            let codes: Vec<&str> = ds.iter().map(|d| d.code).collect();
            assert_eq!(codes, vec!["E166"], "{name}: {ds:?}");
            assert!(
                ds[0]
                    .message
                    .contains("warden events do not wake suspended instances"),
                "{name}: {ds:?}"
            );
            assert_eq!(&src[ds[0].span.start..ds[0].span.end], name);
        }
    }

    #[test]
    fn undeclared_ordinary_correlate_still_reports_e130() {
        let src = "event Next\n  warden_name: Text\n\nagent a\n  memory persistent\n    warden_name: Text\n  correlate on Missing.warden_name\n    mode: wake\n    emit: Next\n  on Next\n    say \"next\"\n  on start\n    say \"hi\"\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        let codes: Vec<&str> = ds.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E130"], "{ds:?}");
    }
}
