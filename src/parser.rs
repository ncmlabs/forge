// FORGE parser: pest Pairs → AST transformation
// One build_X function per grammar rule, recursive descent over pest output.

use pest::Parser;
use pest_derive::Parser;

use crate::ast::*;

#[derive(Parser)]
#[grammar = "grammar/forge.pest"]
pub struct ForgeParser;

type Pair<'a> = pest::iterators::Pair<'a, Rule>;
type Pairs<'a> = pest::iterators::Pairs<'a, Rule>;

// ── Helpers ──────────────────────────────────────────────────

// ponytail: the span base offset is a thread-local so `to_span` and the two raw
// offset sites below can read it without threading `base` through every builder.
thread_local! {
    static SPAN_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn span_base() -> usize {
    SPAN_BASE.with(|b| b.get())
}

fn to_span(pair: &Pair) -> Span {
    let s = pair.as_span();
    let base = span_base();
    Span {
        start: base + s.start(),
        end: base + s.end(),
    }
}

fn spanned<T>(node: T, pair: &Pair) -> Spanned<T> {
    Spanned::new(node, to_span(pair))
}

fn parse_error(pair: &Pair, msg: &str) -> anyhow::Error {
    let (line, col) = pair.as_span().start_pos().line_col();
    anyhow::anyhow!("{}:{}: {}", line, col, msg)
}

// ── Leaf parsers ─────────────────────────────────────────────

fn build_number_lit(pair: Pair) -> anyhow::Result<f64> {
    pair.as_str()
        .parse::<f64>()
        .map_err(|e| parse_error(&pair, &format!("invalid number: {}", e)))
}

fn build_bool_lit(pair: Pair) -> bool {
    pair.as_str() == "true"
}

fn decode_template_escape(pair: &Pair) -> anyhow::Result<char> {
    match pair.as_str() {
        "\\n" => Ok('\n'),
        "\\r" => Ok('\r'),
        "\\t" => Ok('\t'),
        "\\\"" => Ok('"'),
        "\\\\" => Ok('\\'),
        // `\{` / `\}` — literal braces. Lets templates carry placeholder
        // strings (e.g. "{issue_id}") past the parser so runtime helpers
        // such as text.replace can substitute them. Issue #360 (T8.5).
        "\\{" => Ok('{'),
        "\\}" => Ok('}'),
        other => Err(parse_error(
            pair,
            &format!("unsupported escape sequence: {}", other),
        )),
    }
}

fn push_text_part(parts: &mut Vec<Spanned<TemplatePart>>, text: String, span: Span) {
    if text.is_empty() {
        return;
    }

    if let Some(last) = parts.last_mut() {
        if let TemplatePart::Text(existing) = &mut last.node {
            existing.push_str(&text);
            last.span.end = span.end;
            return;
        }
    }

    parts.push(Spanned::new(TemplatePart::Text(text), span));
}

fn build_template_string(pair: Pair) -> anyhow::Result<Vec<Spanned<TemplatePart>>> {
    let mut parts = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::template_part {
            let inner = child.into_inner().next().unwrap();
            match inner.as_rule() {
                Rule::template_text => {
                    push_text_part(&mut parts, inner.as_str().to_string(), to_span(&inner));
                }
                Rule::template_escape => {
                    let decoded = decode_template_escape(&inner)?;
                    push_text_part(&mut parts, decoded.to_string(), to_span(&inner));
                }
                Rule::template_interp => {
                    let expr_pair = inner.into_inner().next().unwrap();
                    let expr = build_expr(expr_pair)?;
                    parts.push(Spanned::new(
                        TemplatePart::Interp(Box::new(expr.clone())),
                        expr.span,
                    ));
                }
                Rule::template_interp_raw => {
                    // Span the whole `{!expr}` so the checker's "removed in
                    // v0.3" diagnostic points at the syntax, not just the expr.
                    let span = to_span(&inner);
                    let expr_pair = inner.into_inner().next().unwrap();
                    let expr = build_expr(expr_pair)?;
                    parts.push(Spanned::new(
                        TemplatePart::RawInterp(Box::new(expr.clone())),
                        span,
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(parts)
}

fn build_plain_template_string(pair: Pair) -> anyhow::Result<String> {
    let parts = build_template_string(pair)?;
    let mut text = String::new();
    for part in parts {
        match part.node {
            TemplatePart::Text(part_text) => text.push_str(&part_text),
            TemplatePart::Interp(_) | TemplatePart::RawInterp(_) => {
                return Err(anyhow::anyhow!(
                    "classify labels must be plain strings without interpolation"
                ));
            }
        }
    }
    Ok(text)
}

fn build_type_name(pair: Pair) -> anyhow::Result<Spanned<TypeName>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner.next().unwrap();

    let base = match first.as_rule() {
        Rule::builtin_type => match first.as_str() {
            "Text" => TypeName::Text,
            "Number" => TypeName::Number,
            "Bool" => TypeName::Bool,
            "Results" => TypeName::Results,
            "Report" => TypeName::Report,
            "Intent" => TypeName::Intent,
            "Summary" => TypeName::Summary,
            "Failure" => TypeName::Failure,
            "Classification" => TypeName::Classification,
            "Conversation" => TypeName::Conversation,
            "Profile" => TypeName::Profile,
            "SearchResults" => TypeName::SearchResults,
            "Request" => TypeName::Request,
            "Response" => TypeName::Response,
            "Headers" => TypeName::Headers,
            "AgentResult" => TypeName::AgentResult,
            other => TypeName::Custom(other.to_string()),
        },
        Rule::ident => TypeName::Custom(first.as_str().to_string()),
        _ => return Err(parse_error(&first, "expected type name")),
    };

    // Check for array suffix
    if let Some(suffix) = inner.next() {
        if suffix.as_rule() == Rule::array_suffix {
            let size = suffix
                .into_inner()
                .next()
                .map(|n| n.as_str().parse::<usize>())
                .transpose()
                .map_err(|e| anyhow::anyhow!("invalid array size: {}", e))?;
            return Ok(Spanned::new(TypeName::Array(Box::new(base), size), span));
        }
    }

    Ok(Spanned::new(base, span))
}

fn build_param(pair: Pair) -> anyhow::Result<Spanned<Param>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let type_name = build_type_name(inner.next().unwrap())?;
    Ok(Spanned::new(Param { name, type_name }, span))
}

fn build_output_type(pair: Pair) -> anyhow::Result<Spanned<OutputType>> {
    let span = to_span(&pair);
    let mut types = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::type_name {
            types.push(build_type_name(child)?);
        }
    }
    Ok(Spanned::new(OutputType { types }, span))
}

fn build_duration(pair: Pair) -> anyhow::Result<Spanned<Duration>> {
    let span = to_span(&pair);
    let s = pair.as_str();

    let (value, unit) = if let Some(stripped) = s.strip_suffix("min") {
        (stripped.parse::<u64>()?, DurationUnit::Minutes)
    } else if let Some(stripped) = s.strip_suffix('h') {
        (stripped.parse::<u64>()?, DurationUnit::Hours)
    } else if let Some(stripped) = s.strip_suffix('m') {
        (stripped.parse::<u64>()?, DurationUnit::Minutes)
    } else if let Some(stripped) = s.strip_suffix('d') {
        (stripped.parse::<u64>()?, DurationUnit::Days)
    } else if let Some(stripped) = s.strip_suffix('s') {
        (stripped.parse::<u64>()?, DurationUnit::Seconds)
    } else {
        return Err(anyhow::anyhow!("invalid duration: {}", s));
    };

    Ok(Spanned::new(Duration { value, unit }, span))
}

// Strip the surrounding double-quotes from an atomic `"..."` rule's text.
fn strip_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}

fn build_time_literal(pair: Pair) -> anyhow::Result<Spanned<TimeOfDay>> {
    let span = to_span(&pair);
    let inner = strip_quotes(pair.as_str());
    let (h, m) = inner
        .split_once(':')
        .ok_or_else(|| parse_error(&pair, "expected HH:MM time literal"))?;
    // Pest atomic rule guarantees ASCII_DIGIT{1,2}:ASCII_DIGIT{2}, so these parses succeed;
    // range validation (0-23, 0-59) happens in the schedule_checker.
    let hour: u8 = h.parse()?;
    let minute: u8 = m.parse()?;
    Ok(Spanned::new(TimeOfDay { hour, minute }, span))
}

fn build_cron_string(pair: Pair) -> Spanned<String> {
    let span = to_span(&pair);
    let inner = strip_quotes(pair.as_str()).to_string();
    Spanned::new(inner, span)
}

fn build_schedule_block(pair: Pair) -> anyhow::Result<Spanned<ScheduleField>> {
    let block_span = to_span(&pair);
    let mut inner = pair.into_inner();

    let name_pair = inner
        .next()
        .ok_or_else(|| anyhow::anyhow!("schedule block missing name"))?;
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut when: Option<Spanned<WhenExpr>> = None;
    let mut mode: Option<Spanned<ScheduleMode>> = None;
    let mut prompt: Option<Spanned<Expr>> = None;
    let mut emit: Option<Spanned<String>> = None;
    let mut precision: Option<Spanned<Precision>> = None;
    let mut duplicates: Vec<Spanned<String>> = Vec::new();

    for option_pair in inner {
        if option_pair.as_rule() != Rule::schedule_option {
            continue;
        }
        let opt_inner = option_pair
            .into_inner()
            .next()
            .ok_or_else(|| anyhow::anyhow!("empty schedule option"))?;
        let opt_span = to_span(&opt_inner);
        match opt_inner.as_rule() {
            Rule::schedule_when => {
                let when_child = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("empty schedule_when"))?;
                let when_span = to_span(&when_child);
                let when_expr = match when_child.as_rule() {
                    Rule::schedule_when_daily => {
                        let time_pair = when_child
                            .into_inner()
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("daily at: missing time literal"))?;
                        let tod = build_time_literal(time_pair)?;
                        WhenExpr::DailyAt(tod.node)
                    }
                    Rule::schedule_when_every => {
                        let dur_pair = when_child
                            .into_inner()
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("every: missing duration"))?;
                        let dur = build_duration(dur_pair)?;
                        WhenExpr::Every(dur.node)
                    }
                    Rule::schedule_when_cron => {
                        let cron_pair = when_child
                            .into_inner()
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("cron: missing string"))?;
                        let cs = build_cron_string(cron_pair);
                        WhenExpr::Cron(cs.node)
                    }
                    other => {
                        return Err(anyhow::anyhow!(
                            "unexpected schedule_when child: {:?}",
                            other
                        ));
                    }
                };
                if when.is_some() {
                    duplicates.push(Spanned::new("when".to_string(), when_span));
                } else {
                    when = Some(Spanned::new(when_expr, when_span));
                }
            }
            Rule::schedule_mode => {
                let mode_val = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("mode: missing value"))?;
                let mode_text = mode_val.as_str();
                let m = match mode_text {
                    "spawn" => ScheduleMode::Spawn,
                    "wake" => ScheduleMode::Wake,
                    other => return Err(anyhow::anyhow!("unexpected mode value: {}", other)),
                };
                if mode.is_some() {
                    duplicates.push(Spanned::new("mode".to_string(), opt_span));
                } else {
                    mode = Some(Spanned::new(m, opt_span));
                }
            }
            Rule::schedule_prompt => {
                let ts_pair = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("prompt: missing string"))?;
                let parts = build_template_string(ts_pair)?;
                let expr = Spanned::new(Expr::Template(parts), opt_span);
                if prompt.is_some() {
                    duplicates.push(Spanned::new("prompt".to_string(), opt_span));
                } else {
                    prompt = Some(expr);
                }
            }
            Rule::schedule_emit => {
                let id_pair = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("emit: missing ident"))?;
                let id_span = to_span(&id_pair);
                let id_text = id_pair.as_str().to_string();
                if emit.is_some() {
                    duplicates.push(Spanned::new("emit".to_string(), opt_span));
                } else {
                    emit = Some(Spanned::new(id_text, id_span));
                }
            }
            Rule::schedule_precision => {
                let val = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("precision: missing value"))?;
                let p = match val.as_str() {
                    "high" => Precision::High,
                    other => return Err(anyhow::anyhow!("unexpected precision value: {}", other)),
                };
                if precision.is_some() {
                    duplicates.push(Spanned::new("precision".to_string(), opt_span));
                } else {
                    precision = Some(Spanned::new(p, opt_span));
                }
            }
            other => {
                return Err(anyhow::anyhow!(
                    "unexpected schedule_option variant: {:?}",
                    other
                ));
            }
        }
    }

    Ok(Spanned::new(
        ScheduleField {
            name,
            when,
            mode,
            prompt,
            emit,
            precision,
            duplicates,
        },
        block_span,
    ))
}

fn build_correlate_block(pair: Pair) -> anyhow::Result<Spanned<CorrelateField>> {
    let block_span = to_span(&pair);
    let mut inner = pair.into_inner();

    let event_pair = inner
        .next()
        .ok_or_else(|| anyhow::anyhow!("correlate block missing event type"))?;
    let event_type = spanned(event_pair.as_str().to_string(), &event_pair);

    let field_pair = inner
        .next()
        .ok_or_else(|| anyhow::anyhow!("correlate block missing field name"))?;
    let field_name = spanned(field_pair.as_str().to_string(), &field_pair);

    let mut mode: Option<Spanned<ScheduleMode>> = None;
    let mut emit: Option<Spanned<String>> = None;
    let mut duplicates: Vec<Spanned<String>> = Vec::new();

    for option_pair in inner {
        if option_pair.as_rule() != Rule::correlate_option {
            continue;
        }
        let opt_inner = option_pair
            .into_inner()
            .next()
            .ok_or_else(|| anyhow::anyhow!("empty correlate option"))?;
        let opt_span = to_span(&opt_inner);
        match opt_inner.as_rule() {
            Rule::correlate_mode => {
                let mode_val = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("mode: missing value"))?;
                let m = match mode_val.as_str() {
                    "spawn" => ScheduleMode::Spawn,
                    "wake" => ScheduleMode::Wake,
                    other => return Err(anyhow::anyhow!("unexpected mode value: {}", other)),
                };
                if mode.is_some() {
                    duplicates.push(Spanned::new("mode".to_string(), opt_span));
                } else {
                    mode = Some(Spanned::new(m, opt_span));
                }
            }
            Rule::correlate_emit => {
                let id_pair = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("emit: missing ident"))?;
                let id_span = to_span(&id_pair);
                let id_text = id_pair.as_str().to_string();
                if emit.is_some() {
                    duplicates.push(Spanned::new("emit".to_string(), opt_span));
                } else {
                    emit = Some(Spanned::new(id_text, id_span));
                }
            }
            other => {
                return Err(anyhow::anyhow!(
                    "unexpected correlate_option variant: {:?}",
                    other
                ));
            }
        }
    }

    Ok(Spanned::new(
        CorrelateField {
            event_type,
            field_name,
            mode,
            emit,
            duplicates,
        },
        block_span,
    ))
}

fn build_webhook_block(pair: Pair) -> anyhow::Result<Spanned<WebhookField>> {
    let block_span = to_span(&pair);
    let mut inner = pair.into_inner();

    let name_pair = inner
        .next()
        .ok_or_else(|| anyhow::anyhow!("webhook block missing trigger name"))?;
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut mode: Option<Spanned<ScheduleMode>> = None;
    let mut emit: Option<Spanned<String>> = None;
    let mut duplicates: Vec<Spanned<String>> = Vec::new();

    for option_pair in inner {
        if option_pair.as_rule() != Rule::webhook_option {
            continue;
        }
        let opt_inner = option_pair
            .into_inner()
            .next()
            .ok_or_else(|| anyhow::anyhow!("empty webhook option"))?;
        let opt_span = to_span(&opt_inner);
        match opt_inner.as_rule() {
            Rule::webhook_mode => {
                let mode_val = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("mode: missing value"))?;
                let m = match mode_val.as_str() {
                    "spawn" => ScheduleMode::Spawn,
                    "wake" => ScheduleMode::Wake,
                    other => return Err(anyhow::anyhow!("unexpected mode value: {}", other)),
                };
                if mode.is_some() {
                    duplicates.push(Spanned::new("mode".to_string(), opt_span));
                } else {
                    mode = Some(Spanned::new(m, opt_span));
                }
            }
            Rule::webhook_emit => {
                let id_pair = opt_inner
                    .into_inner()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("emit: missing ident"))?;
                let id_span = to_span(&id_pair);
                let id_text = id_pair.as_str().to_string();
                if emit.is_some() {
                    duplicates.push(Spanned::new("emit".to_string(), opt_span));
                } else {
                    emit = Some(Spanned::new(id_text, id_span));
                }
            }
            other => {
                return Err(anyhow::anyhow!(
                    "unexpected webhook_option variant: {:?}",
                    other
                ));
            }
        }
    }

    Ok(Spanned::new(
        WebhookField {
            name,
            mode,
            emit,
            duplicates,
        },
        block_span,
    ))
}

fn build_field_def(ident_pair: Pair, type_pair: Pair) -> anyhow::Result<Spanned<FieldDef>> {
    let base = span_base();
    let start = base + ident_pair.as_span().start();
    let end = base + type_pair.as_span().end();
    let name = ident_pair.as_str().to_string();
    let type_name = build_type_name(type_pair)?;
    Ok(Spanned::new(
        FieldDef { name, type_name },
        Span { start, end },
    ))
}

fn build_import_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();

    let layer_list = inner.next().unwrap();
    let mut layers = Vec::new();
    for child in layer_list.into_inner() {
        if child.as_rule() == Rule::ident {
            let layer = match child.as_str() {
                "knowledge" => ImportLayer::Knowledge,
                "memory" => ImportLayer::Memory,
                "config" => ImportLayer::Config,
                other => {
                    return Err(parse_error(
                        &child,
                        &format!("unknown import layer: {}", other),
                    ))
                }
            };
            layers.push(spanned(layer, &child));
        }
    }

    let source_pair = inner.next().unwrap();
    let source = {
        let sp = to_span(&source_pair);
        let parts = build_template_string(source_pair)?;
        Spanned::new(Expr::Template(parts), sp)
    };

    let alias_pair = inner.next().unwrap();
    let alias = spanned(alias_pair.as_str().to_string(), &alias_pair);

    Ok(Spanned::new(
        TopLevel::Import(ImportDecl {
            layers,
            source,
            alias,
        }),
        span,
    ))
}

fn build_knowledge_block(pair: Pair) -> anyhow::Result<Spanned<KnowledgeDecl>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let store_path_pair = inner.next().unwrap();
    let store_path = {
        let sp = to_span(&store_path_pair);
        let parts = build_template_string(store_path_pair)?;
        Spanned::new(Expr::Template(parts), sp)
    };

    let mut max_entries = None;
    let mut retention = None;
    let mut imports = Vec::new();
    let mut project_id = None;

    for child in inner {
        if child.as_rule() == Rule::knowledge_option {
            let opt_inner = child.into_inner().next().unwrap();
            match opt_inner.as_rule() {
                Rule::number_lit => {
                    let val = build_number_lit(opt_inner.clone())?;
                    max_entries = Some(spanned(val, &opt_inner));
                }
                Rule::duration => {
                    retention = Some(build_duration(opt_inner)?);
                }
                Rule::ident_list => {
                    for id in opt_inner.into_inner() {
                        if id.as_rule() == Rule::ident {
                            imports.push(spanned(id.as_str().to_string(), &id));
                        }
                    }
                }
                Rule::knowledge_project_id => {
                    // `project_id: <expr>` — expr is the only inner child (#359).
                    let expr_pair = opt_inner.into_inner().next().unwrap();
                    project_id = Some(build_expr(expr_pair)?);
                }
                _ => {}
            }
        }
    }

    Ok(Spanned::new(
        KnowledgeDecl {
            store_path,
            project_id,
            max_entries,
            retention,
            imports,
        },
        span,
    ))
}

// ── Expressions ──────────────────────────────────────────────

fn build_atom(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::template_string => {
            let parts = build_template_string(inner.clone())?;
            Ok(Spanned::new(Expr::Template(parts), span))
        }
        Rule::number_lit => {
            let n = build_number_lit(inner)?;
            Ok(Spanned::new(Expr::NumberLit(n), span))
        }
        Rule::bool_lit => {
            let b = build_bool_lit(inner);
            Ok(Spanned::new(Expr::BoolLit(b), span))
        }
        Rule::array_lit => {
            let mut elems = Vec::new();
            for child in inner.into_inner() {
                if child.as_rule() == Rule::expr {
                    elems.push(build_expr(child)?);
                }
            }
            Ok(Spanned::new(Expr::ArrayLit(elems), span))
        }
        Rule::type_dot_access => {
            let mut children = inner.into_inner();
            let type_pair = children.next().unwrap();
            let field_pair = children.next().unwrap();
            let type_name = match type_pair.as_str() {
                "Text" => TypeName::Text,
                "Number" => TypeName::Number,
                "Bool" => TypeName::Bool,
                "Results" => TypeName::Results,
                "Report" => TypeName::Report,
                "Intent" => TypeName::Intent,
                "Summary" => TypeName::Summary,
                "Failure" => TypeName::Failure,
                "Classification" => TypeName::Classification,
                "Conversation" => TypeName::Conversation,
                "Profile" => TypeName::Profile,
                "SearchResults" => TypeName::SearchResults,
                "Request" => TypeName::Request,
                "Response" => TypeName::Response,
                "Headers" => TypeName::Headers,
                "AgentResult" => TypeName::AgentResult,
                other => TypeName::Custom(other.to_string()),
            };
            Ok(Spanned::new(
                Expr::TypeAccess(
                    spanned(type_name, &type_pair),
                    spanned(field_pair.as_str().to_string(), &field_pair),
                ),
                span,
            ))
        }
        Rule::ident => Ok(Spanned::new(Expr::Ident(inner.as_str().to_string()), span)),
        Rule::expr => {
            // Parenthesized expression
            let inner_expr = build_expr(inner)?;
            Ok(Spanned::new(Expr::Paren(Box::new(inner_expr)), span))
        }
        _ => Err(parse_error(
            &inner,
            &format!("unexpected atom rule: {:?}", inner.as_rule()),
        )),
    }
}

fn build_call_arg(pair: Pair) -> anyhow::Result<Spanned<CallArg>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();

    // Check if first child is a label (ident followed by expr) or just an expr
    let first = inner.next().unwrap();
    if first.as_rule() == Rule::ident {
        if let Some(second) = inner.next() {
            // labeled argument: ident : expr
            let value = build_expr(second)?;
            return Ok(Spanned::new(
                CallArg {
                    label: Some(spanned(first.as_str().to_string(), &first)),
                    value,
                },
                span,
            ));
        }
    }

    // Unlabeled — first is the expr
    let value = build_expr(first)?;
    Ok(Spanned::new(CallArg { label: None, value }, span))
}

fn build_arg_list(pair: Pair) -> anyhow::Result<Vec<Spanned<CallArg>>> {
    let mut args = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::call_arg {
            args.push(build_call_arg(child)?);
        }
    }
    Ok(args)
}

fn build_call_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(Expr::Call(CallExpr { name, args }), span))
}

fn build_constructor_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let type_pair = inner.next().unwrap();
    let type_name = match type_pair.as_str() {
        "Text" => TypeName::Text,
        "Number" => TypeName::Number,
        "Bool" => TypeName::Bool,
        "Results" => TypeName::Results,
        "Report" => TypeName::Report,
        "Intent" => TypeName::Intent,
        "Summary" => TypeName::Summary,
        "Failure" => TypeName::Failure,
        "Classification" => TypeName::Classification,
        "Conversation" => TypeName::Conversation,
        "Profile" => TypeName::Profile,
        "SearchResults" => TypeName::SearchResults,
        "Request" => TypeName::Request,
        "Response" => TypeName::Response,
        "Headers" => TypeName::Headers,
        "AgentResult" => TypeName::AgentResult,
        other => TypeName::Custom(other.to_string()),
    };
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(
        Expr::Constructor(ConstructorExpr {
            type_name: spanned(type_name, &type_pair),
            args,
        }),
        span,
    ))
}

fn build_string_arg(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::template_string => {
            let span = to_span(&inner);
            let parts = build_template_string(inner)?;
            Ok(Spanned::new(Expr::Template(parts), span))
        }
        Rule::ident => Ok(spanned(Expr::Ident(inner.as_str().to_string()), &inner)),
        _ => Err(parse_error(&inner, "expected string or ident")),
    }
}

fn build_exec_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    let arg = build_string_arg(inner)?;
    Ok(Spanned::new(Expr::Exec(Box::new(arg)), span))
}

fn build_command_arg(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::array_lit => {
            let span = to_span(&inner);
            let mut elems = Vec::new();
            for child in inner.into_inner() {
                if child.as_rule() == Rule::expr {
                    elems.push(build_expr(child)?);
                }
            }
            Ok(Spanned::new(Expr::ArrayLit(elems), span))
        }
        Rule::string_arg => build_string_arg(inner),
        _ => Err(parse_error(&inner, "expected string or array")),
    }
}

fn build_env_map(pair: Pair) -> anyhow::Result<Vec<Spanned<EnvEntry>>> {
    let mut entries = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::env_entry {
            let span = to_span(&child);
            let mut inner = child.into_inner();
            let key_pair = inner.next().unwrap();
            let key = spanned(key_pair.as_str().to_string(), &key_pair);
            let value = build_expr(inner.next().unwrap())?;
            entries.push(Spanned::new(EnvEntry { key, value }, span));
        }
    }
    Ok(entries)
}

fn build_command_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let cmd = build_command_arg(inner.next().unwrap())?;
    let mut working_dir = None;
    let mut timeout = None;
    let mut background = None;
    let mut env = None;
    for modifier in inner {
        let child = modifier.into_inner().next().unwrap();
        match child.as_rule() {
            Rule::string_arg => working_dir = Some(Box::new(build_string_arg(child)?)),
            Rule::duration => timeout = Some(build_duration(child)?),
            Rule::bool_lit => background = Some(spanned(build_bool_lit(child.clone()), &child)),
            Rule::env_map => env = Some(build_env_map(child)?),
            _ => {}
        }
    }
    Ok(Spanned::new(
        Expr::Command(CommandExpr {
            cmd: Box::new(cmd),
            working_dir,
            timeout,
            background,
            env,
        }),
        span,
    ))
}

fn build_session_hook(pair: Pair) -> anyhow::Result<Spanned<SessionHook>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let event_pair = inner.next().unwrap();
    let event = spanned(event_pair.as_str().to_string(), &event_pair);
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(SessionHook { event, args }, span))
}

fn build_session_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name = build_string_arg(inner.next().unwrap())?;
    let mut agent = None;
    let mut prompt = None;
    let mut tools = None;
    let mut timeout = None;
    let mut budget = None;
    let mut gives = None;
    let mut on_progress = None;
    let mut on_complete = None;
    let mut isolate = None;

    for modifier in inner {
        match modifier.as_rule() {
            Rule::session_agent_modifier => {
                let value_pair = modifier.into_inner().next().unwrap();
                agent = Some(Box::new(build_string_arg(value_pair)?));
            }
            Rule::session_prompt_modifier => {
                let value_pair = modifier.into_inner().next().unwrap();
                prompt = Some(Box::new(build_string_arg(value_pair)?));
            }
            Rule::session_tools_modifier => {
                let value_pair = modifier.into_inner().next().unwrap();
                tools = Some(Box::new(build_expr(value_pair)?));
            }
            Rule::session_timeout_modifier => {
                let value_pair = modifier.into_inner().next().unwrap();
                timeout = Some(build_duration(value_pair)?);
            }
            Rule::session_budget_modifier => {
                let value_pair = modifier.into_inner().next().unwrap();
                budget = Some(Box::new(build_expr(value_pair)?));
            }
            Rule::session_gives_modifier => {
                gives = Some(Spanned::new(TypeName::AgentResult, to_span(&modifier)));
            }
            Rule::session_hook_modifier => {
                let modifier_span = to_span(&modifier);
                let mut parts = modifier.into_inner();
                let kind_pair = parts.next().unwrap();
                let hook_pair = parts.next().unwrap();
                let hook = build_session_hook(hook_pair)?;
                match kind_pair.as_str() {
                    "progress" => on_progress = Some(Spanned::new(hook.node, modifier_span)),
                    "complete" => on_complete = Some(Spanned::new(hook.node, modifier_span)),
                    _ => return Err(parse_error(&kind_pair, "unknown session hook kind")),
                }
            }
            Rule::session_isolate_modifier => {
                let mod_span = to_span(&modifier);
                let branch_arg = modifier.into_inner().next().unwrap();
                let branch_expr = build_string_arg(branch_arg)?;
                isolate = Some(IsolateConfig {
                    strategy: Spanned::new(IsolateStrategy::Worktree, mod_span),
                    branch: Box::new(branch_expr),
                });
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        Expr::Session(Box::new(SessionExpr {
            name: Box::new(name),
            agent,
            prompt,
            tools,
            timeout,
            budget,
            gives,
            on_progress,
            on_complete,
            isolate,
        })),
        span,
    ))
}

fn build_command_method_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let method_pair = inner.next().unwrap();
    let method = spanned(method_pair.as_str().to_string(), &method_pair);
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(Expr::CommandMethod(method, args), span))
}

fn build_session_method_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let method_pair = inner.next().unwrap();
    let method = spanned(method_pair.as_str().to_string(), &method_pair);
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(Expr::SessionMethod(method, args), span))
}

fn build_reason_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let prompt_pair = inner.next().unwrap();
    let prompt = build_string_arg(prompt_pair)?;
    let phase = inner.next().map(build_phase_clause).transpose()?;
    Ok(Spanned::new(
        Expr::Reason(crate::ast::ReasonExpr {
            prompt: Box::new(prompt),
            phase,
        }),
        span,
    ))
}

// Extract the inner `phase_ident` from a `phase_clause` Pair. The outer pair
// is a `phase_clause` whose only meaningful inner child is the phase ident.
fn build_phase_clause(pair: Pair) -> anyhow::Result<Spanned<String>> {
    let ident_pair = pair
        .into_inner()
        .find(|p| p.as_rule() == Rule::phase_ident)
        .ok_or_else(|| anyhow::anyhow!("phase_clause missing phase_ident"))?;
    Ok(spanned(ident_pair.as_str().to_string(), &ident_pair))
}

fn build_search_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    let arg = build_string_arg(inner)?;
    Ok(Spanned::new(Expr::Search(Box::new(arg)), span))
}

fn build_recall_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    let arg = build_string_arg(inner)?;
    Ok(Spanned::new(Expr::Recall(Box::new(arg)), span))
}

fn build_classify_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let input_pair = inner.next().unwrap();
    let input = build_atom(input_pair)?;
    let label_list = inner.next().unwrap();
    let mut labels = Vec::new();
    for child in label_list.into_inner() {
        if child.as_rule() == Rule::template_string {
            let text = build_plain_template_string(child.clone())?;
            labels.push(spanned(text.to_string(), &child));
        }
    }
    let phase = inner.next().map(build_phase_clause).transpose()?;
    Ok(Spanned::new(
        Expr::Classify(ClassifyExpr {
            input: Box::new(input),
            labels,
            phase,
        }),
        span,
    ))
}

fn build_try_or_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let try_expr = build_and_expr(inner.next().unwrap())?;
    let or_expr = build_expr(inner.next().unwrap())?;
    Ok(Spanned::new(
        Expr::TryOr(Box::new(try_expr), Box::new(or_expr)),
        span,
    ))
}

fn build_pipe_term(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::command_method_expr => build_command_method_expr(inner),
        Rule::command_expr => build_command_expr(inner),
        Rule::session_method_expr => build_session_method_expr(inner),
        Rule::session_expr => build_session_expr(inner),
        Rule::exec_expr => build_exec_expr(inner),
        Rule::find_expr => build_find_expr(inner),
        Rule::reason_expr => build_reason_expr(inner),
        Rule::classify_expr => build_classify_expr(inner),
        Rule::search_expr => build_search_expr(inner),
        Rule::recall_expr => build_recall_expr(inner),
        Rule::try_or_expr => build_try_or_expr(inner),
        Rule::constructor_expr => build_constructor_expr(inner),
        Rule::call_expr => build_call_expr(inner),
        Rule::atom => build_atom(inner),
        _ => Err(parse_error(
            &inner,
            &format!("unexpected pipe_term rule: {:?}", inner.as_rule()),
        )),
    }
}

fn build_find_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner.next().unwrap();

    // If the first child is an ident, this is `find all <template> [where lifecycle == <state>]`
    // If the first child is a string_arg, this is `find <alias>`
    match first.as_rule() {
        Rule::ident => {
            // `find all <template>` — first ident is the template name
            let template = spanned(first.as_str().to_string(), &first);
            let kind = if let Some(state_pair) = inner.next() {
                // `find all <template> where lifecycle == <state>`
                let state = spanned(state_pair.as_str().to_string(), &state_pair);
                FindKind::AllByTemplateFiltered(template, state)
            } else {
                FindKind::AllByTemplate(template)
            };
            Ok(Spanned::new(Expr::Find(Box::new(FindExpr { kind })), span))
        }
        Rule::string_arg => {
            // `find <alias>`
            let alias = build_string_arg(first)?;
            Ok(Spanned::new(
                Expr::Find(Box::new(FindExpr {
                    kind: FindKind::ByAlias(alias),
                })),
                span,
            ))
        }
        _ => Err(parse_error(
            &first,
            &format!("unexpected find_expr child: {:?}", first.as_rule()),
        )),
    }
}

fn build_postfix_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let base_pair = inner.next().unwrap();
    let result = build_pipe_term(base_pair)?;
    let ops: Vec<Pair> = inner.filter(|p| p.as_rule() == Rule::postfix_op).collect();
    apply_postfix_ops(result, ops, span)
}

/// Maximum postfix operators (`.field`, `.method()`, `[index]`) on one
/// expression. A longer chain is a left-nested `Box` spine that every AST
/// walk recurses over; 256 survives a debug build on a 2 MiB stack with
/// headroom (1024 terms still check, 2000 abort), so deeper chains become
/// a parse diagnostic instead of a stack overflow.
pub const MAX_POSTFIX_OPS: usize = 256;

fn apply_postfix_ops(
    mut result: Spanned<Expr>,
    ops: Vec<Pair>,
    span: Span,
) -> anyhow::Result<Spanned<Expr>> {
    for (index, op_pair) in ops.into_iter().enumerate() {
        if index >= MAX_POSTFIX_OPS {
            return Err(anyhow::Error::new(PostfixLimit {
                offset: span_base() + op_pair.as_span().start(),
            }));
        }
        let op_str = op_pair.as_str();
        let op_span = Span {
            start: result.span.start,
            end: span_base() + op_pair.as_span().end(),
        };
        let mut op_inner = op_pair.into_inner();

        if op_str.starts_with('[') {
            // Index: [expr]
            let idx_expr = build_expr(op_inner.next().unwrap())?;
            result = Spanned::new(Expr::Index(Box::new(result), Box::new(idx_expr)), op_span);
        } else if op_str.starts_with('.') {
            if let Some(first_child) = op_inner.next() {
                if first_child.as_rule() == Rule::ident {
                    // Check if method call (has parens) or field access.
                    // Zero-arg method calls like .len() have no arg_list child,
                    // so we also check whether the raw text contains '('.
                    if let Some(arg_list) = op_inner.next() {
                        let args = build_arg_list(arg_list)?;
                        result = Spanned::new(
                            Expr::MethodCall(
                                Box::new(result),
                                spanned(first_child.as_str().to_string(), &first_child),
                                args,
                            ),
                            op_span,
                        );
                    } else if op_str.contains('(') {
                        // Zero-arg method call: .len(), .count()
                        result = Spanned::new(
                            Expr::MethodCall(
                                Box::new(result),
                                spanned(first_child.as_str().to_string(), &first_child),
                                vec![],
                            ),
                            op_span,
                        );
                    } else {
                        result = Spanned::new(
                            Expr::FieldAccess(
                                Box::new(result),
                                spanned(first_child.as_str().to_string(), &first_child),
                            ),
                            op_span,
                        );
                    }
                } else {
                    // Unexpected child — treat as glob
                    result = Spanned::new(Expr::GlobAccess(Box::new(result)), op_span);
                }
            } else {
                // No children — must be glob: .*
                result = Spanned::new(Expr::GlobAccess(Box::new(result)), op_span);
            }
        }
    }

    // Preserve original span if no postfix ops
    if result.span.start == span.start && result.span.end != span.end {
        result.span = span;
    }

    Ok(result)
}

fn build_fan_out_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let children: Vec<Pair> = pair.into_inner().collect();
    if children.len() == 1 {
        let child = children.into_iter().next().unwrap();
        return if child.as_rule() == Rule::expr {
            // Parenthesized expression; keep the paren node and its span.
            let inner = build_expr(child)?;
            Ok(Spanned::new(Expr::Paren(Box::new(inner)), span))
        } else {
            build_postfix_expr(child)
        };
    }
    let mut exprs = Vec::with_capacity(children.len());
    let mut ops = Vec::new();
    let mut first_op_start = None;
    let mut first_offset = None;
    for (i, child) in children.into_iter().enumerate() {
        if i == 0 {
            first_offset = Some(span_base() + child.as_span().start());
        }
        match child.as_rule() {
            Rule::expr if i == 0 => exprs.push(build_expr(child)?),
            Rule::postfix_expr => exprs.push(build_postfix_expr(child)?),
            Rule::postfix_op => {
                if first_op_start.is_none() {
                    first_op_start = Some(span_base() + child.as_span().start());
                }
                ops.push(child);
            }
            _ => {}
        }
    }
    let base_end = first_op_start.unwrap_or(span.end);
    let base_span = Span {
        start: span.start,
        end: base_end,
    };
    // A fan-out (`|` present, so more than one branch) may only start with a
    // postfix expression: `BinOp`, `UnaryOp` and `Compose` are the only
    // top-level forms `build_expr` can produce above postfix level.
    if exprs.len() > 1
        && matches!(
            exprs[0].node,
            Expr::BinOp(..) | Expr::UnaryOp(..) | Expr::Compose(_)
        )
    {
        return Err(anyhow::Error::new(FanOutBranch {
            offset: first_offset.unwrap_or(span.start),
        }));
    }
    let base = if exprs.len() == 1 {
        // The single parenthesized alternative always wraps in Paren.
        let inner = exprs.into_iter().next().unwrap();
        Spanned::new(Expr::Paren(Box::new(inner)), base_span)
    } else {
        Spanned::new(Expr::FanOut(exprs), base_span)
    };
    apply_postfix_ops(base, ops, span)
}

fn build_unary_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner.next().unwrap();

    if first.as_rule() == Rule::unary_op {
        let op = match first.as_str().trim() {
            "not" => UnaryOp::Not,
            "-" => UnaryOp::Neg,
            _ => return Err(parse_error(&first, "unexpected unary op")),
        };
        let operand = build_fan_out_expr(inner.next().unwrap())?;
        Ok(Spanned::new(
            Expr::UnaryOp(spanned(op, &first), Box::new(operand)),
            span,
        ))
    } else {
        build_fan_out_expr(first)
    }
}

fn build_multiplicative_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let mut left = build_unary_expr(inner.next().unwrap())?;

    while let Some(op_pair) = inner.next() {
        let op = match op_pair.as_str() {
            "*" => BinOp::Mul,
            "/" => BinOp::Div,
            _ => return Err(parse_error(&op_pair, "expected * or /")),
        };
        let right = build_unary_expr(inner.next().unwrap())?;
        left = Spanned::new(
            Expr::BinOp(Box::new(left), spanned(op, &op_pair), Box::new(right)),
            span,
        );
    }
    Ok(left)
}

fn build_additive_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let mut left = build_multiplicative_expr(inner.next().unwrap())?;

    while let Some(op_pair) = inner.next() {
        let op = match op_pair.as_str() {
            "+" => BinOp::Add,
            "-" => BinOp::Sub,
            _ => return Err(parse_error(&op_pair, "expected + or -")),
        };
        let right = build_multiplicative_expr(inner.next().unwrap())?;
        left = Spanned::new(
            Expr::BinOp(Box::new(left), spanned(op, &op_pair), Box::new(right)),
            span,
        );
    }
    Ok(left)
}

fn build_comparison_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let left = build_additive_expr(inner.next().unwrap())?;

    if let Some(op_pair) = inner.next() {
        let op = match op_pair.as_str() {
            "==" => BinOp::Eq,
            "!=" => BinOp::Ne,
            ">=" => BinOp::Ge,
            "<=" => BinOp::Le,
            ">" => BinOp::Gt,
            "<" => BinOp::Lt,
            _ => return Err(parse_error(&op_pair, "expected comparison op")),
        };
        let right = build_additive_expr(inner.next().unwrap())?;
        Ok(Spanned::new(
            Expr::BinOp(Box::new(left), spanned(op, &op_pair), Box::new(right)),
            span,
        ))
    } else {
        Ok(left)
    }
}

fn build_and_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let mut left = build_comparison_expr(inner.next().unwrap())?;

    for right_pair in inner {
        let right = build_comparison_expr(right_pair)?;
        left = Spanned::new(
            Expr::BinOp(
                Box::new(left),
                Spanned::new(BinOp::And, span),
                Box::new(right),
            ),
            span,
        );
    }
    Ok(left)
}

fn build_or_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let mut left = build_and_expr(inner.next().unwrap())?;

    for right_pair in inner {
        let right = build_and_expr(right_pair)?;
        left = Spanned::new(
            Expr::BinOp(
                Box::new(left),
                Spanned::new(BinOp::Or, span),
                Box::new(right),
            ),
            span,
        );
    }
    Ok(left)
}

fn build_compose_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    let span = to_span(&pair);
    let children: Vec<Pair> = pair.into_inner().collect();
    if children.len() == 1 {
        return build_or_expr(children.into_iter().next().unwrap());
    }
    let mut exprs = Vec::new();
    for child in children {
        exprs.push(build_or_expr(child)?);
    }
    Ok(Spanned::new(Expr::Compose(exprs), span))
}

fn build_expr(pair: Pair) -> anyhow::Result<Spanned<Expr>> {
    // expr wraps compose_expr
    let inner = pair.into_inner().next().unwrap();
    build_compose_expr(inner)
}

// ── Confidence predicates ────────────────────────────────────

fn build_conf_predicate(pair: Pair) -> anyhow::Result<Spanned<ConfidencePred>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let subject_pair = inner.next().unwrap();
    let subject = spanned(subject_pair.as_str().to_string(), &subject_pair);

    let second = inner.next().unwrap();
    let level = if second.as_rule() == Rule::conf_level {
        match second.as_str() {
            "sure" => ConfLevel::Sure(None),
            "unsure" => ConfLevel::Unsure,
            "unreliable" => ConfLevel::Unreliable,
            "conflicted" => ConfLevel::Conflicted,
            _ => return Err(parse_error(&second, "unexpected confidence level")),
        }
    } else {
        // sure(above: N) — second is the number_lit
        let threshold = build_number_lit(second)?;
        ConfLevel::Sure(Some(threshold))
    };

    Ok(Spanned::new(
        ConfidencePred {
            subject,
            level: Spanned::new(level, span),
        },
        span,
    ))
}

// ── Statements ───────────────────────────────────────────────

fn build_bind_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let expr = build_expr(inner.next().unwrap())?;
    Ok(Spanned::new(Stmt::Bind(name, expr), span))
}

fn build_give_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let expr = build_expr(inner.next().unwrap())?;
    let metas = if let Some(meta_list) = inner.next() {
        meta_list
            .into_inner()
            .map(|meta_pair| {
                let meta_span = to_span(&meta_pair);
                let mut parts = meta_pair.into_inner();
                let key_pair = parts.next().unwrap();
                let key = spanned(key_pair.as_str().to_string(), &key_pair);
                let value = build_expr(parts.next().unwrap())?;
                Ok(Spanned::new(GiveMeta { key, value }, meta_span))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(Stmt::Give(expr, metas), span))
}

fn build_say_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let expr = build_expr(pair.into_inner().next().unwrap())?;
    Ok(Spanned::new(Stmt::Say(expr), span))
}

fn build_escalate_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let target_pair = pair.into_inner().next().unwrap();
    Ok(Spanned::new(
        Stmt::Escalate(spanned(target_pair.as_str().to_string(), &target_pair)),
        span,
    ))
}

fn build_memory_update_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let field_pair = inner.next().unwrap();
    let field = spanned(field_pair.as_str().to_string(), &field_pair);

    // Collect remaining children to disambiguate index vs value
    let remaining: Vec<Pair> = inner.collect();
    let (index, value) = if remaining.len() == 2 {
        // memory.field[idx] = value
        let idx = build_expr(remaining[0].clone())?;
        let val = build_expr(remaining[1].clone())?;
        (Some(idx), val)
    } else {
        // memory.field = value
        let val = build_expr(remaining[0].clone())?;
        (None, val)
    };

    Ok(Spanned::new(Stmt::MemoryUpdate(field, index, value), span))
}

fn build_expr_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let expr = build_expr(pair.into_inner().next().unwrap())?;
    Ok(Spanned::new(Stmt::ExprStmt(expr), span))
}

fn build_emit_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let args = if let Some(arg_list) = inner.next() {
        build_arg_list(arg_list)?
    } else {
        Vec::new()
    };
    Ok(Spanned::new(Stmt::Emit(name, args), span))
}

fn build_transition_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let target_pair = pair.into_inner().next().unwrap();
    Ok(Spanned::new(
        Stmt::TransitionTo(spanned(target_pair.as_str().to_string(), &target_pair)),
        span,
    ))
}

fn build_start_timer_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let context = inner.next().map(|p| build_expr(p)).transpose()?;
    Ok(Spanned::new(Stmt::StartTimer { name, context }, span))
}

fn build_cancel_timer_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let context = inner.next().map(|p| build_expr(p)).transpose()?;
    Ok(Spanned::new(Stmt::CancelTimer { name, context }, span))
}

fn build_reset_timer_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let name_pair = pair.into_inner().next().unwrap();
    Ok(Spanned::new(
        Stmt::ResetTimer(spanned(name_pair.as_str().to_string(), &name_pair)),
        span,
    ))
}

fn build_forward_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let what = build_expr(inner.next().unwrap())?;
    let to = build_expr(inner.next().unwrap())?;
    Ok(Spanned::new(Stmt::Forward(what, to), span))
}

fn build_learn_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let child = inner.next().unwrap();

    let source = match child.as_rule() {
        Rule::learn_from_interaction => {
            let arg_list = child.into_inner().next().unwrap();
            let args = build_arg_list(arg_list)?;
            LearnSource::FromInteraction(args)
        }
        Rule::learn_from_document => {
            let string_arg = child.into_inner().next().unwrap();
            let expr = build_string_arg(string_arg)?;
            LearnSource::FromDocument(expr)
        }
        Rule::learn_direct => {
            let string_arg = child.into_inner().next().unwrap();
            let expr = build_string_arg(string_arg)?;
            LearnSource::Direct(expr)
        }
        _ => {
            return Err(parse_error(
                &child,
                &format!("unexpected learn rule: {:?}", child.as_rule()),
            ));
        }
    };

    // Parse optional category clause
    let category = if let Some(cat_pair) = inner.next() {
        let string_arg = cat_pair.into_inner().next().unwrap();
        Some(build_string_arg(string_arg)?)
    } else {
        None
    };

    Ok(Spanned::new(
        Stmt::Learn(Spanned::new(source, span), category),
        span,
    ))
}

fn build_spawn_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let inner = pair.into_inner();

    // Peek at the structure to determine if there's a binding prefix.
    // Grammar: (ident ~ "=" ~)? ~ "spawn" ~ ident ~ ("as" ~ string_arg)? ~ (spawn_option)*
    // The children are: optional binding ident, template ident, optional alias, zero+ options.
    let mut binding: Option<Spanned<String>> = None;
    let mut template: Option<Spanned<String>> = None;
    let mut alias: Option<Spanned<Expr>> = None;
    let mut options: Vec<Spanned<SpawnOption>> = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::ident => {
                // First ident could be binding or template.
                // If we haven't set template yet and binding is already set, this is template.
                // If neither is set, we tentatively store as template;
                // but if another ident follows, the first was binding.
                if template.is_none() {
                    if binding.is_none() {
                        // Could be binding or template — store tentatively
                        template = Some(spanned(child.as_str().to_string(), &child));
                    } else {
                        template = Some(spanned(child.as_str().to_string(), &child));
                    }
                } else {
                    // We already have a template, so the previous template was actually binding
                    binding = template.take();
                    template = Some(spanned(child.as_str().to_string(), &child));
                }
            }
            Rule::string_arg => {
                // This is the alias after "as"
                alias = Some(build_string_arg(child)?);
            }
            Rule::spawn_option => {
                let opt_span = to_span(&child);
                let opt_inner = child.into_inner().next().unwrap();
                let option = match opt_inner.as_rule() {
                    Rule::spawn_isolate_option => {
                        let branch_arg = opt_inner.into_inner().next().unwrap();
                        let branch_expr = build_string_arg(branch_arg)?;
                        let strategy_span = opt_span;
                        SpawnOption::Isolate(IsolateConfig {
                            strategy: Spanned::new(IsolateStrategy::Worktree, strategy_span),
                            branch: Box::new(branch_expr),
                        })
                    }
                    Rule::spawn_knowledge_option => {
                        let pred = opt_inner.into_inner().next().unwrap(); // spawn_knowledge_pred
                        let cat_str_arg = pred.into_inner().next().unwrap(); // string_arg

                        // Keep the whole expression: the category is evaluated when
                        // the agent is spawned, so `"TASKS"`, `"{topic}"` and `topic`
                        // all work (#538).
                        SpawnOption::KnowledgeFilter(build_string_arg(cat_str_arg)?)
                    }
                    Rule::spawn_confidence_cap_option => {
                        let expr_pair = opt_inner.into_inner().next().unwrap();
                        let expr = build_expr(expr_pair)?;
                        SpawnOption::ConfidenceCap(expr)
                    }
                    Rule::spawn_memory_option => {
                        let mut mem_inner = opt_inner.into_inner();
                        let field_pair = mem_inner.next().unwrap();
                        let field = spanned(field_pair.as_str().to_string(), &field_pair);
                        let expr_pair = mem_inner.next().unwrap();
                        let val = build_expr(expr_pair)?;
                        SpawnOption::MemoryInit(field, val)
                    }
                    _ => {
                        return Err(parse_error(
                            &opt_inner,
                            &format!("unexpected spawn option: {:?}", opt_inner.as_rule()),
                        ));
                    }
                };
                options.push(Spanned::new(option, opt_span));
            }
            _ => {}
        }
    }

    let template =
        template.ok_or_else(|| anyhow::anyhow!("spawn statement missing template agent name"))?;

    Ok(Spanned::new(
        Stmt::Spawn(Box::new(SpawnStmt {
            binding,
            template,
            alias,
            options,
        })),
        span,
    ))
}

fn build_retire_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let inner = pair.into_inner();

    let mut target: Option<Spanned<Expr>> = None;
    let mut knowledge_export: Option<Spanned<Expr>> = None;

    for child in inner {
        match child.as_rule() {
            Rule::string_arg if target.is_none() => {
                // First string_arg is the target alias
                target = Some(build_string_arg(child)?);
            }
            Rule::retire_option => {
                let opt_inner = child.into_inner().next().unwrap();
                if opt_inner.as_rule() == Rule::retire_knowledge_export {
                    let path_arg = opt_inner.into_inner().next().unwrap();
                    knowledge_export = Some(build_string_arg(path_arg)?);
                }
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        Stmt::Retire(Box::new(RetireStmt {
            target,
            knowledge_export,
        })),
        span,
    ))
}

// ── Control flow statements ──────────────────────────────────

fn build_when_clause(pair: Pair) -> anyhow::Result<Spanned<WhenClause>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let pred = build_conf_predicate(inner.next().unwrap())?;
    let body_pair = inner.next().unwrap();
    let body = build_statement(body_pair)?;
    Ok(Spanned::new(
        WhenClause {
            predicate: pred,
            body,
        },
        span,
    ))
}

fn build_else_clause(pair: Pair) -> anyhow::Result<Spanned<ElseClause>> {
    let span = to_span(&pair);
    let body_pair = pair.into_inner().next().unwrap();
    let body = build_statement(body_pair)?;
    Ok(Spanned::new(ElseClause { body }, span))
}

fn build_when_block(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut clauses = Vec::new();
    let mut else_body = None;

    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::when_clause | Rule::when_clause_i3 | Rule::when_clause_i1 => {
                clauses.push(build_when_clause(child)?);
            }
            Rule::else_clause => {
                else_body = Some(build_else_clause(child)?);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        Stmt::When(Box::new(WhenBlock { clauses, else_body })),
        span,
    ))
}

fn build_pattern(pair: Pair) -> anyhow::Result<Spanned<Pattern>> {
    let span = to_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::wildcard_pattern => Ok(Spanned::new(Pattern::Wildcard, span)),
        Rule::binding_pattern => Ok(Spanned::new(
            Pattern::Binding(inner.as_str().to_string()),
            span,
        )),
        Rule::constructor_pattern => {
            let s = inner.as_str();
            let mut children = inner.into_inner();
            // Constructor name is not a separate rule — it's part of the atomic pattern
            // Parse from string: name is uppercase start, then optional (patterns)
            if let Some(first_child) = children.next() {
                // Has sub-patterns
                let name_end = s.find('(').unwrap_or(s.len());
                let name = s[..name_end].to_string();
                let mut patterns = vec![build_pattern(first_child)?];
                for child in children {
                    if child.as_rule() == Rule::pattern {
                        patterns.push(build_pattern(child)?);
                    }
                }
                Ok(Spanned::new(Pattern::Constructor(name, patterns), span))
            } else {
                // No sub-patterns
                Ok(Spanned::new(
                    Pattern::Constructor(s.to_string(), Vec::new()),
                    span,
                ))
            }
        }
        _ => Err(parse_error(&inner, "unexpected pattern rule")),
    }
}

fn build_match_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let subject = build_expr(inner.next().unwrap())?;
    let mut arms = Vec::new();

    for child in inner {
        if child.as_rule() == Rule::match_arm {
            let arm_span = to_span(&child);
            let mut arm_inner = child.into_inner();
            let pattern = build_pattern(arm_inner.next().unwrap())?;
            let body = build_statement(arm_inner.next().unwrap())?;
            arms.push(Spanned::new(MatchArm { pattern, body }, arm_span));
        }
    }

    Ok(Spanned::new(
        Stmt::Match(Box::new(MatchBlock { subject, arms })),
        span,
    ))
}

fn build_if_else_stmt(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let source = pair.as_str();
    let base_offset = pair.as_span().start();
    let children: Vec<Pair> = pair.into_inner().collect();

    // Find the position of each child relative to the if_else_stmt span.
    // Between consecutive children, check the source text for "else if" or "else"
    // keywords to determine grouping.

    // Group children by scanning the source text gaps between them.
    // Groups: [condition, then_stmts...], [else_if_cond, stmts...], ..., [else_stmts...]
    let mut groups: Vec<(bool, Vec<Pair>)> = Vec::new(); // (has_condition, children)
    let mut current_group: Vec<Pair> = Vec::new();
    let mut current_has_cond = true; // First group has the "if" condition

    for (i, child) in children.into_iter().enumerate() {
        if i > 0 {
            // Check source text between previous child's end and this child's start
            let prev_end = current_group
                .last()
                .map(|p: &Pair| p.as_span().end())
                .unwrap();
            let this_start = child.as_span().start();
            let gap = &source[(prev_end - base_offset)..(this_start - base_offset)];

            // Look for "else if" or "else" in the gap
            let gap_trimmed = gap.replace(['\n', '\r', ' '], "");
            if gap_trimmed.contains("elseif") {
                // New else-if group
                groups.push((current_has_cond, std::mem::take(&mut current_group)));
                current_has_cond = true;
            } else if gap_trimmed.contains("else") {
                // New else group (no condition)
                groups.push((current_has_cond, std::mem::take(&mut current_group)));
                current_has_cond = false;
            }
        }
        current_group.push(child);
    }
    if !current_group.is_empty() {
        groups.push((current_has_cond, current_group));
    }

    // First group: condition + then body
    let first = groups.remove(0);
    let mut first_iter = first.1.into_iter();
    let condition = build_expr(first_iter.next().unwrap())?;
    let mut then_body = Vec::new();
    for child in first_iter {
        then_body.push(build_statement(child)?);
    }

    let mut else_ifs = Vec::new();
    let mut else_body = None;

    for (has_cond, group_children) in groups {
        if has_cond {
            let mut iter = group_children.into_iter();
            let cond = build_expr(iter.next().unwrap())?;
            let mut body = Vec::new();
            for child in iter {
                body.push(build_statement(child)?);
            }
            else_ifs.push((cond, body));
        } else {
            let mut body = Vec::new();
            for child in group_children {
                body.push(build_statement(child)?);
            }
            else_body = Some(body);
        }
    }

    Ok(Spanned::new(
        Stmt::IfElse(Box::new(IfElseBlock {
            condition,
            then_body,
            else_ifs,
            else_body,
        })),
        span,
    ))
}

fn build_for_loop(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let binding_pair = inner.next().unwrap();
    let binding = spanned(binding_pair.as_str().to_string(), &binding_pair);
    let iterable = build_expr(inner.next().unwrap())?;
    let mut body = Vec::new();
    for child in inner {
        body.push(build_statement(child)?);
    }
    Ok(Spanned::new(
        Stmt::For(Box::new(ForLoop {
            binding,
            iterable,
            body,
        })),
        span,
    ))
}

fn build_statement(pair: Pair) -> anyhow::Result<Spanned<Stmt>> {
    // statement / statement_i3 / statement_i4 / statement_inline all have
    // a single inner child that is the actual statement variant
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        // `statement_i1` falls back to `statement`; unwrap that level too.
        Rule::statement | Rule::statement_i1 => build_statement(inner),
        Rule::when_block | Rule::when_block_i3 | Rule::when_block_i1 => build_when_block(inner),
        Rule::match_stmt | Rule::match_stmt_i3 | Rule::match_stmt_i1 => build_match_stmt(inner),
        Rule::if_else_stmt | Rule::if_else_stmt_i3 | Rule::if_else_stmt_i1 => {
            build_if_else_stmt(inner)
        }
        Rule::for_loop | Rule::for_loop_i3 | Rule::for_loop_i1 => build_for_loop(inner),
        Rule::spawn_stmt | Rule::spawn_stmt_i3 | Rule::spawn_stmt_i1 => build_spawn_stmt(inner),
        Rule::retire_stmt | Rule::retire_stmt_i3 | Rule::retire_stmt_i1 => build_retire_stmt(inner),
        Rule::bind_stmt => build_bind_stmt(inner),
        Rule::give_stmt => build_give_stmt(inner),
        Rule::say_stmt => build_say_stmt(inner),
        Rule::escalate_stmt => build_escalate_stmt(inner),
        Rule::memory_update_stmt => build_memory_update_stmt(inner),
        Rule::emit_stmt => build_emit_stmt(inner),
        Rule::learn_stmt => build_learn_stmt(inner),
        Rule::transition_stmt => build_transition_stmt(inner),
        Rule::start_timer_stmt => build_start_timer_stmt(inner),
        Rule::cancel_timer_stmt => build_cancel_timer_stmt(inner),
        Rule::reset_timer_stmt => build_reset_timer_stmt(inner),
        Rule::forward_stmt => build_forward_stmt(inner),
        Rule::expr_stmt => build_expr_stmt(inner),
        _ => Err(parse_error(
            &inner,
            &format!("unexpected statement rule: {:?}", inner.as_rule()),
        )),
    }
}

// ── Declarations ─────────────────────────────────────────────

fn build_use_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut capabilities = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::cap_path {
            capabilities.push(spanned(child.as_str().to_string(), &child));
        }
    }
    Ok(Spanned::new(TopLevel::Use(UseDecl { capabilities }), span))
}

fn build_event_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let mut fields = Vec::new();

    let remaining: Vec<Pair> = inner.collect();
    let mut i = 0;
    while i + 1 < remaining.len() {
        if remaining[i].as_rule() == Rule::ident && remaining[i + 1].as_rule() == Rule::type_name {
            fields.push(build_field_def(
                remaining[i].clone(),
                remaining[i + 1].clone(),
            )?);
            i += 2;
        } else {
            i += 1;
        }
    }

    Ok(Spanned::new(
        TopLevel::Event(EventDecl { name, fields }),
        span,
    ))
}

fn build_states_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let mut transitions = Vec::new();

    for child in inner {
        if child.as_rule() == Rule::state_transition {
            let t_span = to_span(&child);
            let mut t_inner = child.into_inner();
            let from_pair = t_inner.next().unwrap();
            let to_pair = t_inner.next().unwrap();
            let condition = t_inner.next().map(|p| build_expr(p)).transpose()?;
            transitions.push(Spanned::new(
                StateTransition {
                    from: spanned(from_pair.as_str().to_string(), &from_pair),
                    to: spanned(to_pair.as_str().to_string(), &to_pair),
                    condition,
                },
                t_span,
            ));
        }
    }

    Ok(Spanned::new(
        TopLevel::States(StatesDecl { name, transitions }),
        span,
    ))
}

fn build_type_def_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let mut fields = Vec::new();

    let remaining: Vec<Pair> = inner.collect();
    let mut i = 0;
    while i + 1 < remaining.len() {
        if remaining[i].as_rule() == Rule::ident && remaining[i + 1].as_rule() == Rule::type_name {
            fields.push(build_field_def(
                remaining[i].clone(),
                remaining[i + 1].clone(),
            )?);
            i += 2;
        } else {
            i += 1;
        }
    }

    Ok(Spanned::new(
        TopLevel::TypeDef(TypeDefDecl { name, fields }),
        span,
    ))
}

fn build_needs_clause(pair: Pair) -> anyhow::Result<Vec<Spanned<Param>>> {
    let mut params = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::param {
            params.push(build_param(child)?);
        }
    }
    Ok(params)
}

fn build_do_block(pair: Pair) -> anyhow::Result<Vec<Spanned<Stmt>>> {
    let mut stmts = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::statement {
            stmts.push(build_statement(child)?);
        }
    }
    Ok(stmts)
}

fn build_task_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut needs = Vec::new();
    let mut gives = None;
    let mut body = None;
    let mut if_fails = None;

    for child in inner {
        match child.as_rule() {
            Rule::needs_clause => {
                needs = build_needs_clause(child)?;
            }
            Rule::gives_clause => {
                let gc_inner = child.into_inner().next().unwrap();
                gives = Some(build_output_type(gc_inner)?);
            }
            Rule::do_block => {
                let stmts = build_do_block(child.clone())?;
                body = Some(spanned(TaskBody::Do(stmts), &child));
            }
            Rule::is_clause => {
                let expr_pair = child.clone().into_inner().next().unwrap();
                let expr = build_compose_expr(expr_pair)?;
                body = Some(spanned(TaskBody::Is(Box::new(expr)), &child));
            }
            Rule::if_fails_block => {
                let mut stmts = Vec::new();
                for stmt_child in child.into_inner() {
                    if stmt_child.as_rule() == Rule::statement {
                        stmts.push(build_statement(stmt_child)?);
                    }
                }
                if_fails = Some(stmts);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Task(TaskDecl {
            name,
            needs,
            gives,
            body: body.unwrap(),
            if_fails,
        }),
        span,
    ))
}

fn build_pure_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut needs = Vec::new();
    let mut gives = None;
    let mut body = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::needs_clause => {
                needs = build_needs_clause(child)?;
            }
            Rule::gives_clause => {
                let gc_inner = child.into_inner().next().unwrap();
                gives = Some(build_output_type(gc_inner)?);
            }
            Rule::do_block => {
                body = build_do_block(child)?;
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Pure(PureDecl {
            name,
            needs,
            gives,
            body,
        }),
        span,
    ))
}

fn build_endpoint_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut params = Vec::new();
    let mut return_type = None;
    let mut body = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::param_list => {
                for p in child.into_inner() {
                    if p.as_rule() == Rule::param {
                        params.push(build_param(p)?);
                    }
                }
            }
            Rule::output_type => {
                return_type = Some(build_output_type(child)?);
            }
            Rule::statement_i1 => {
                body.push(build_statement(child)?);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Endpoint(EndpointDecl {
            name,
            params,
            return_type,
            body,
        }),
        span,
    ))
}

fn build_needs_ref(pair: Pair) -> NeedsRef {
    let s = pair.as_str();
    let dot = s.find('.').unwrap();
    let stage = s[..dot].to_string();
    let field_str = &s[dot + 1..];
    let field = if field_str == "*" {
        NeedsRefField::Glob
    } else {
        NeedsRefField::Named(field_str.to_string())
    };
    NeedsRef { stage, field }
}

fn build_stage_block(pair: Pair) -> anyhow::Result<Spanned<StageDecl>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut needs = Vec::new();
    let mut body = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::needs_ref_list => {
                for ref_child in child.into_inner() {
                    if ref_child.as_rule() == Rule::needs_ref {
                        let ref_span = to_span(&ref_child);
                        needs.push(Spanned::new(build_needs_ref(ref_child), ref_span));
                    }
                }
            }
            Rule::statement => {
                body.push(build_statement(child)?);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(StageDecl { name, needs, body }, span))
}

fn build_flow_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut needs = Vec::new();
    let mut gives = None;
    let mut stages = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::needs_clause => {
                needs = build_needs_clause(child)?;
            }
            Rule::gives_clause => {
                let gc_inner = child.into_inner().next().unwrap();
                gives = Some(build_output_type(gc_inner)?);
            }
            Rule::stage_block => {
                stages.push(build_stage_block(child)?);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Flow(FlowDecl {
            name,
            needs,
            gives,
            stages,
        }),
        span,
    ))
}

fn build_fail_policy(pair: Pair) -> anyhow::Result<Spanned<FailPolicy>> {
    let span = to_span(&pair);
    let s = pair.as_str().trim();

    if s == "silent" {
        return Ok(Spanned::new(FailPolicy::Silent, span));
    }
    if s == "log" {
        return Ok(Spanned::new(FailPolicy::Log, span));
    }
    if s == "escalate" {
        return Ok(Spanned::new(FailPolicy::Escalate, span));
    }
    if s == "crash" {
        return Ok(Spanned::new(FailPolicy::Crash, span));
    }

    // "give expr"
    let expr_pair = pair.into_inner().next().unwrap();
    let expr = build_expr(expr_pair)?;
    Ok(Spanned::new(FailPolicy::Give(expr), span))
}

fn build_requires_clause(pair: Pair) -> anyhow::Result<Spanned<RequiresClause>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let condition = build_expr(inner.next().unwrap())?;
    let on_fail = inner.next().map(|p| build_fail_policy(p)).transpose()?;
    Ok(Spanned::new(RequiresClause { condition, on_fail }, span))
}

fn build_on_handler(pair: Pair) -> anyhow::Result<Spanned<OnHandler>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let event_pair = inner.next().unwrap();
    let event = spanned(event_pair.as_str().to_string(), &event_pair);

    let mut params = Vec::new();
    let mut payload_type = None;
    let mut requires = Vec::new();
    let mut body = Vec::new();

    for child in inner {
        match child.as_rule() {
            Rule::param_list => {
                for p in child.into_inner() {
                    if p.as_rule() == Rule::param {
                        params.push(build_param(p)?);
                    }
                }
            }
            Rule::type_name => {
                payload_type = Some(build_type_name(child)?);
            }
            Rule::requires_clause => {
                requires.push(build_requires_clause(child)?);
            }
            Rule::statement => {
                body.push(build_statement(child)?);
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        OnHandler {
            event,
            params,
            payload_type,
            requires,
            body,
        },
        span,
    ))
}

fn build_agent_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let exportable = pair.as_str().starts_with("exportable");
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut lifecycle = None;
    let mut memory = Vec::new();
    let mut memory_persistent = false;
    let mut knowledge = None;
    let mut allows: Vec<Spanned<String>> = Vec::new();
    let mut timers = Vec::new();
    let mut schedules = Vec::new();
    let mut correlates = Vec::new();
    let mut webhooks = Vec::new();
    let mut subscriptions = Vec::new();
    let mut warden_override = Vec::new();
    let mut handlers = Vec::new();
    let mut stuck_policy = None;

    for child in inner {
        match child.as_rule() {
            Rule::warden_override_block => {
                warden_override = build_warden_override(child)?;
            }
            Rule::lifecycle_clause => {
                let lc_ident = child.into_inner().next().unwrap();
                lifecycle = Some(spanned(lc_ident.as_str().to_string(), &lc_ident));
            }
            Rule::knowledge_block => {
                knowledge = Some(build_knowledge_block(child)?);
            }
            Rule::allows_clause => {
                for pat_pair in child.into_inner() {
                    if pat_pair.as_rule() == Rule::skill_pattern {
                        allows.push(spanned(pat_pair.as_str().to_string(), &pat_pair));
                    }
                }
            }
            Rule::memory_block => {
                // Detect optional "persistent" keyword: grammar puts it on the
                // first line right after "memory", before the newline.
                let first_line = child.as_str().lines().next().unwrap_or("");
                memory_persistent = first_line.contains("persistent");
                let mem_children: Vec<Pair> = child.into_inner().collect();
                let mut i = 0;
                while i + 1 < mem_children.len() {
                    if mem_children[i].as_rule() == Rule::ident
                        && mem_children[i + 1].as_rule() == Rule::type_name
                    {
                        memory.push(build_field_def(
                            mem_children[i].clone(),
                            mem_children[i + 1].clone(),
                        )?);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            Rule::timer_field => {
                let tf_span = to_span(&child);
                let mut tf_inner = child.into_inner();
                let timer_name_pair = tf_inner.next().unwrap();
                let timer_name = spanned(timer_name_pair.as_str().to_string(), &timer_name_pair);
                let dur = build_duration(tf_inner.next().unwrap())?;
                timers.push(Spanned::new(
                    TimerField {
                        name: timer_name,
                        duration: dur,
                    },
                    tf_span,
                ));
            }
            Rule::schedule_block => {
                schedules.push(build_schedule_block(child)?);
            }
            Rule::correlate_block => {
                correlates.push(build_correlate_block(child)?);
            }
            Rule::webhook_block => {
                webhooks.push(build_webhook_block(child)?);
            }
            Rule::subscribe_line => {
                let sl_span = to_span(&child);
                let mut sl_inner = child.into_inner();
                let ev_pair = sl_inner.next().unwrap();
                let event_name = spanned(ev_pair.as_str().to_string(), &ev_pair);
                let filter = sl_inner.next().map(|p| build_expr(p)).transpose()?;
                subscriptions.push(Spanned::new(SubscribeDecl { event_name, filter }, sl_span));
            }
            Rule::on_handler => {
                handlers.push(build_on_handler(child)?);
            }
            Rule::stuck_policy => {
                let sp_span = to_span(&child);
                let sp_inner = child.into_inner();
                let mut turns = None;
                let mut sp_body = Vec::new();

                for sp_child in sp_inner {
                    match sp_child.as_rule() {
                        Rule::number_lit => {
                            turns = Some(sp_child.as_str().parse::<u64>()?);
                        }
                        Rule::statement => {
                            sp_body.push(build_statement(sp_child)?);
                        }
                        _ => {}
                    }
                }

                stuck_policy = Some(Spanned::new(
                    StuckPolicy {
                        turns,
                        body: sp_body,
                    },
                    sp_span,
                ));
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Agent(Box::new(AgentDecl {
            exportable,
            name,
            lifecycle,
            memory,
            memory_persistent,
            knowledge,
            allows,
            timers,
            schedules,
            correlates,
            webhooks,
            subscriptions,
            warden_override,
            handlers,
            stuck_policy,
        })),
        span,
    ))
}

fn build_pool_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    // workers: Type * count
    let worker_type_pair = inner.next().unwrap();
    let worker_type = spanned(worker_type_pair.as_str().to_string(), &worker_type_pair);
    let count_pair = inner.next().unwrap();
    let worker_count = spanned(build_number_lit(count_pair.clone())?, &count_pair);

    // strategy
    let strategy_pair = inner.next().unwrap();
    let strategy = build_pool_strategy(strategy_pair)?;

    let mut timeout = None;
    let mut fallback = None;

    for child in inner {
        match child.as_rule() {
            Rule::duration => {
                timeout = Some(build_duration(child)?);
            }
            Rule::ident => {
                fallback = Some(spanned(child.as_str().to_string(), &child));
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Pool(PoolDecl {
            name,
            worker_type,
            worker_count,
            strategy,
            timeout,
            fallback,
        }),
        span,
    ))
}

fn build_pool_strategy(pair: Pair) -> anyhow::Result<Spanned<PoolStrategy>> {
    let span = to_span(&pair);
    let s = pair.as_str().trim();

    if s == "fastest" {
        return Ok(Spanned::new(PoolStrategy::Fastest, span));
    }
    if s == "all" {
        return Ok(Spanned::new(PoolStrategy::All, span));
    }
    if s == "majority" {
        return Ok(Spanned::new(PoolStrategy::Majority, span));
    }
    if s.starts_with("quorum(") {
        let n_pair = pair.into_inner().next().unwrap();
        let n = build_number_lit(n_pair)?;
        return Ok(Spanned::new(PoolStrategy::Quorum(n), span));
    }
    if s.starts_with("first(") {
        let n_pair = pair.into_inner().next().unwrap();
        let n = build_number_lit(n_pair)?;
        return Ok(Spanned::new(PoolStrategy::First(n), span));
    }

    Err(anyhow::anyhow!("unknown pool strategy: {}", s))
}

// ── Warden ──────────────────────────────────────────────────

fn build_failure_type(pair: &Pair) -> anyhow::Result<Spanned<FailureType>> {
    let span = to_span(pair);
    let ft = match pair.as_str() {
        "stuck" => FailureType::Stuck,
        "crash" => FailureType::Crash,
        "hallucination" => FailureType::Hallucination,
        "contradiction" => FailureType::Contradiction,
        "budget" => FailureType::Budget,
        "timeout" => FailureType::Timeout,
        other => {
            return Err(parse_error(
                pair,
                &format!("unknown failure type: {}", other),
            ))
        }
    };
    Ok(Spanned::new(ft, span))
}

fn build_ward_response(pair: &Pair) -> anyhow::Result<Spanned<WardResponse>> {
    let span = to_span(pair);
    let wr = match pair.as_str() {
        "nudge" => WardResponse::Nudge,
        "downgrade" => WardResponse::Downgrade,
        "restart" => WardResponse::Restart,
        "replace" => WardResponse::Replace,
        "escalate" => WardResponse::Escalate,
        other => {
            return Err(parse_error(
                pair,
                &format!("unknown ward response: {}", other),
            ))
        }
    };
    Ok(Spanned::new(wr, span))
}

fn build_ward_scope(pair: &Pair) -> anyhow::Result<Spanned<WardScope>> {
    let span = to_span(pair);
    let ws = match pair.as_str() {
        "self" => WardScope::This,
        "downstream" => WardScope::Downstream,
        "all" => WardScope::All,
        other => return Err(parse_error(pair, &format!("unknown ward scope: {}", other))),
    };
    Ok(Spanned::new(ws, span))
}

fn build_ward_policy(pair: Pair) -> anyhow::Result<Spanned<WardPolicy>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();

    let ft_pair = inner.next().unwrap();
    let failure_type = build_failure_type(&ft_pair)?;

    let resp_pair = inner.next().unwrap();
    let response = build_ward_response(&resp_pair)?;

    let scope_pair = inner.next().unwrap();
    let scope = build_ward_scope(&scope_pair)?;

    let mut after_clauses = Vec::new();
    for child in inner {
        if child.as_rule() == Rule::after_clause {
            let ac_span = to_span(&child);
            let mut ac_inner = child.into_inner();
            let count_pair = ac_inner.next().unwrap();
            let count = count_pair
                .as_str()
                .parse::<u64>()
                .map_err(|e| parse_error(&count_pair, &format!("invalid count: {}", e)))?;
            let ac_resp_pair = ac_inner.next().unwrap();
            let ac_response = build_ward_response(&ac_resp_pair)?;
            after_clauses.push(Spanned::new(
                AfterClause {
                    count,
                    response: ac_response,
                },
                ac_span,
            ));
        }
    }

    Ok(Spanned::new(
        WardPolicy {
            failure_type,
            response,
            scope,
            after_clauses,
        },
        span,
    ))
}

fn build_warden_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut manages = Vec::new();
    let mut policies = Vec::new();
    let mut max_retries = None;

    for child in inner {
        match child.as_rule() {
            Rule::manages_clause => {
                for id_child in child.into_inner() {
                    if id_child.as_rule() == Rule::ident_list {
                        for id_pair in id_child.into_inner() {
                            if id_pair.as_rule() == Rule::ident {
                                manages.push(spanned(id_pair.as_str().to_string(), &id_pair));
                            }
                        }
                    }
                }
            }
            Rule::ward_policy => {
                policies.push(build_ward_policy(child)?);
            }
            Rule::max_retries_clause => {
                let mr_span = to_span(&child);
                let mut mr_inner = child.into_inner();
                let count_pair = mr_inner.next().unwrap();
                let count = count_pair.as_str().parse::<u64>().map_err(|e| {
                    parse_error(&count_pair, &format!("invalid max_retries: {}", e))
                })?;
                let dur_pair = mr_inner.next().unwrap();
                let window = build_duration(dur_pair)?;
                max_retries = Some(Spanned::new(MaxRetries { count, window }, mr_span));
            }
            _ => {}
        }
    }

    Ok(Spanned::new(
        TopLevel::Warden(WardenDecl {
            name,
            manages,
            policies,
            max_retries,
        }),
        span,
    ))
}

fn build_warden_override(pair: Pair) -> anyhow::Result<Vec<Spanned<WardPolicy>>> {
    let mut policies = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::ward_policy {
            policies.push(build_ward_policy(child)?);
        }
    }
    Ok(policies)
}

fn build_contract_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);
    let mut methods = Vec::new();

    for child in inner {
        if child.as_rule() == Rule::can_signature {
            let sig_span = to_span(&child);
            let mut sig_inner = child.into_inner();
            let method_name_pair = sig_inner.next().unwrap();
            let method_name = method_name_pair.as_str().to_string();

            let mut params = Vec::new();
            let mut return_type = None;

            for sig_child in sig_inner {
                match sig_child.as_rule() {
                    Rule::param_list => {
                        for p in sig_child.into_inner() {
                            if p.as_rule() == Rule::param {
                                params.push(build_param(p)?);
                            }
                        }
                    }
                    Rule::type_name => {
                        return_type = Some(build_type_name(sig_child)?);
                    }
                    _ => {}
                }
            }

            methods.push(Spanned::new(
                CanSignature {
                    name: method_name,
                    params,
                    return_type: return_type.unwrap(),
                },
                sig_span,
            ));
        }
    }

    Ok(Spanned::new(
        TopLevel::Contract(ContractDecl { name, methods }),
        span,
    ))
}

fn build_system_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let name = spanned(name_pair.as_str().to_string(), &name_pair);

    let mut bindings = Vec::new();
    let mut wiring = Vec::new();

    // Collect remaining children
    let remaining: Vec<Pair> = inner.collect();
    let mut i = 0;

    // Look for pairs of ident : ident (bindings from the use block)
    while i + 1 < remaining.len() {
        if remaining[i].as_rule() == Rule::ident && remaining[i + 1].as_rule() == Rule::ident {
            let alias_span = to_span(&remaining[i]);
            bindings.push(Spanned::new(
                SystemBinding {
                    alias: remaining[i].as_str().to_string(),
                    target: remaining[i + 1].as_str().to_string(),
                },
                alias_span,
            ));
            i += 2;
        } else {
            break;
        }
    }

    // Remaining are wiring expressions (compose_expr)
    while i < remaining.len() {
        let child = &remaining[i];
        if child.as_rule() == Rule::compose_expr {
            wiring.push(build_compose_expr(child.clone())?);
        }
        i += 1;
    }

    Ok(Spanned::new(
        TopLevel::System(SystemDecl {
            name,
            bindings,
            wiring,
        }),
        span,
    ))
}

fn build_fn_main_decl(pair: Pair) -> anyhow::Result<Spanned<TopLevel>> {
    let span = to_span(&pair);
    let mut body = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::statement_i1 {
            body.push(build_statement(child)?);
        }
    }
    Ok(Spanned::new(TopLevel::FnMain(FnMainDecl { body }), span))
}

fn build_boundary_directive(pair: Pair) -> anyhow::Result<Spanned<BoundaryDirective>> {
    let span = to_span(&pair);
    let kind_pair = pair.into_inner().next().unwrap();
    let kind = match kind_pair.as_str() {
        "server" => BoundaryKind::Server,
        "client" => BoundaryKind::Client,
        "shared" => BoundaryKind::Shared,
        other => {
            return Err(parse_error(
                &kind_pair,
                &format!("unknown boundary: {}", other),
            ))
        }
    };
    Ok(Spanned::new(
        BoundaryDirective {
            kind: spanned(kind, &kind_pair),
        },
        span,
    ))
}

// ── Top-level ────────────────────────────────────────────────

fn build_program(pairs: Pairs) -> anyhow::Result<Program> {
    let mut boundary = None;
    let mut items = Vec::new();

    // The top-level Pairs has one `program` pair — unwrap into its children
    let program_pair = pairs.into_iter().next().unwrap();
    for pair in program_pair.into_inner() {
        match pair.as_rule() {
            Rule::boundary_directive => {
                boundary = Some(build_boundary_directive(pair)?);
            }
            Rule::top_level => {
                let inner = pair.into_inner().next().unwrap();
                let item = match inner.as_rule() {
                    Rule::import_decl => build_import_decl(inner)?,
                    Rule::use_decl => build_use_decl(inner)?,
                    Rule::task_decl => build_task_decl(inner)?,
                    Rule::pure_decl => build_pure_decl(inner)?,
                    Rule::event_decl => build_event_decl(inner)?,
                    Rule::states_decl => build_states_decl(inner)?,
                    Rule::type_decl => build_type_def_decl(inner)?,
                    Rule::endpoint_decl => build_endpoint_decl(inner)?,
                    Rule::flow_decl => build_flow_decl(inner)?,
                    Rule::agent_decl => build_agent_decl(inner)?,
                    Rule::pool_decl => build_pool_decl(inner)?,
                    Rule::warden_decl => build_warden_decl(inner)?,
                    Rule::contract_decl => build_contract_decl(inner)?,
                    Rule::system_decl => build_system_decl(inner)?,
                    Rule::fn_main_decl => build_fn_main_decl(inner)?,
                    _ => {
                        return Err(parse_error(
                            &inner,
                            &format!("unexpected top-level rule: {:?}", inner.as_rule()),
                        ))
                    }
                };
                items.push(item);
            }
            Rule::EOI => {}
            _ => {}
        }
    }

    Ok(Program { boundary, items })
}

// ── Public API ───────────────────────────────────────────────

/// A postfix chain past [`MAX_POSTFIX_OPS`], carried inside `anyhow` from
/// `apply_postfix_ops` so `parse_source` can turn it into an `E001`
/// diagnostic at the offending operator instead of an internal error.
#[derive(Debug)]
struct PostfixLimit {
    offset: usize,
}

impl std::fmt::Display for PostfixLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "postfix chain exceeds the maximum of {MAX_POSTFIX_OPS} operators"
        )
    }
}

impl std::error::Error for PostfixLimit {}

/// A fan-out whose first branch carries an operator (`(n + 1 | n)`), carried
/// inside `anyhow` from `build_fan_out_expr` so `parse_source` can turn it
/// into an `E001` diagnostic at that branch.
#[derive(Debug)]
struct FanOutBranch {
    offset: usize,
}

impl std::fmt::Display for FanOutBranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fan-out branch with an operator needs parentheses")
    }
}

impl std::error::Error for FanOutBranch {}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("{message}")]
    Syntax {
        message: String,
        span_start: usize,
        span_end: usize,
    },
    #[error("{0}")]
    Internal(String),
}

impl ParseError {
    pub fn to_diagnostic(&self, file: &str) -> crate::diagnostic::Diagnostic {
        match self {
            ParseError::Syntax {
                message,
                span_start,
                span_end,
            } => crate::diagnostic::Diagnostic::error(
                "E001",
                file,
                message.clone(),
                *span_start..*span_end,
                "parse error here",
            ),
            ParseError::Internal(msg) => {
                crate::diagnostic::Diagnostic::error("E002", file, msg.clone(), 0..0, msg.clone())
            }
        }
    }
}

pub fn parse(source: &str) -> Result<Program, ParseError> {
    parse_at(source, 0)
}

/// Parse `source` adding `base` to every span's byte offsets.
///
/// A composed program reparses each source at a cumulative base, so its spans
/// are unique across files and can be mapped back to a file and local span
/// (#519). The base is restored before returning, error included.
pub fn parse_at(source: &str, base: usize) -> Result<Program, ParseError> {
    let prev = SPAN_BASE.with(|b| b.replace(base));
    let parsed = parse_source(source);
    SPAN_BASE.with(|b| b.set(prev));
    parsed
}

/// A grammar rule as named in an error message, without the indent level that
/// only tells variants of one rule apart (`statement_i3` -> `statement`).
fn rule_name(rule: &Rule) -> String {
    let name = format!("{rule:?}").to_lowercase();
    let name = match name.rsplit_once("_i") {
        Some((base, "1" | "3" | "4")) => base,
        _ => &name,
    };
    name.replace('_', " ")
}

/// Name a misplaced `needs`/`gives` header clause (#886) instead of reporting
/// the body that could not start after it.
fn header_clause_error(source: &str, error_start: usize) -> Option<(String, usize)> {
    let error_start = error_start.min(source.len());
    let line_start = source[..error_start].rfind('\n').map_or(0, |i| i + 1);
    let indent_len = source[line_start..]
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let clause_start = line_start + indent_len;
    if error_start != line_start && error_start != clause_start {
        return None;
    }
    let indent = &source[line_start..clause_start];
    let lines: Vec<&str> = source.lines().collect();
    let here = source[..line_start].matches('\n').count();
    let skip = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
    let clause = |line: &str| -> Option<(bool, String)> {
        let rest = line.strip_prefix(indent)?;
        let needs = rest.starts_with("needs");
        let rest = rest.strip_prefix(if needs { "needs" } else { "gives" })?;
        rest.starts_with([' ', '\t']).then(|| {
            (
                needs,
                rest.split('#').next().unwrap_or("").trim().to_string(),
            )
        })
    };
    let (needs_error, _) = clause(lines.get(here).copied()?)?;
    let mut first = here;
    while first > 0 && (skip(lines[first - 1]) || clause(lines[first - 1]).is_some()) {
        first -= 1;
    }
    let mut end = here + 1;
    while end < lines.len() && (skip(lines[end]) || clause(lines[end]).is_some()) {
        end += 1;
    }
    let mut lists: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut before = [0usize; 2];
    for (i, &line) in lines.iter().enumerate().take(end).skip(first) {
        if skip(line) {
            continue;
        }
        let (needs, text) = clause(line)?;
        let kind = usize::from(!needs);
        before[kind] += usize::from(i < here);
        if !lists[kind].contains(&text) {
            lists[kind].push(text);
        }
    }
    let needs = lists[0].join(", ");
    let gives = lists[1].join(" or ");
    // Only a line the grammar accepts is a help; else the original error stays.
    let is =
        |rule, text: &str| ForgeParser::parse(rule, text).is_ok_and(|pairs| pairs.as_str() == text);
    let needs_ok = is(Rule::param_list, &needs) || is(Rule::needs_ref_list, &needs);
    let gives_ok = is(Rule::output_type, &gives);
    if (needs_error && !needs_ok) || ((!needs_error || before[0] == 0) && !gives_ok) {
        return None;
    }
    let message = match (needs_error, before) {
        (true, [n, _]) if n > 0 => format!("only one `needs` line: write `needs {needs}`"),
        (true, [_, g]) if g > 0 => format!(
            "`needs` and `gives` are in the wrong order: write `needs {needs}` then `gives {gives}`"
        ),
        (false, [_, g]) if g > 0 => format!("only one `gives` line: write `gives {gives}`"),
        _ => return None,
    };
    Some((message, clause_start))
}

fn parse_source(source: &str) -> Result<Program, ParseError> {
    check_nesting_depth(source)?;
    let pairs = ForgeParser::parse(Rule::program, source).map_err(|e| {
        let (start, end) = match e.location {
            pest::error::InputLocation::Pos(p) => (p, (p + 1).min(source.len())),
            pest::error::InputLocation::Span((s, e)) => (s, e),
        };
        // Extract just the variant description (e.g. "expected statement")
        let message = match &e.variant {
            pest::error::ErrorVariant::ParsingError {
                positives,
                negatives,
            } => {
                let mut parts = Vec::new();
                if !positives.is_empty() {
                    let names: Vec<String> = positives.iter().map(rule_name).collect();
                    parts.push(format!("expected {}", names.join(", ")));
                }
                if !negatives.is_empty() {
                    let names: Vec<String> = negatives.iter().map(rule_name).collect();
                    parts.push(format!("unexpected {}", names.join(", ")));
                }
                if parts.is_empty() {
                    "syntax error".to_string()
                } else {
                    parts.join("; ")
                }
            }
            pest::error::ErrorVariant::CustomError { message } => message.clone(),
        };
        let (message, start, end) = match header_clause_error(source, start) {
            Some((message, offset)) => (message, offset, offset + "needs".len()),
            None => (message, start, end),
        };
        ParseError::Syntax {
            message,
            span_start: start,
            span_end: end,
        }
    })?;

    build_program(pairs).map_err(|e| {
        if let Some(limit) = e.downcast_ref::<PostfixLimit>() {
            ParseError::Syntax {
                message: format!(
                    "postfix chain exceeds the maximum of {MAX_POSTFIX_OPS} operators"
                ),
                span_start: limit.offset,
                span_end: limit.offset + 1,
            }
        } else if let Some(branch) = e.downcast_ref::<FanOutBranch>() {
            ParseError::Syntax {
                message: "fan-out branch with an operator needs parentheses".to_string(),
                span_start: branch.offset,
                span_end: branch.offset + 1,
            }
        } else {
            ParseError::Internal(e.to_string())
        }
    })
}

/// Maximum nesting of parentheses, calls, arrays and maps in one expression.
/// Keeps the recursive descent parser and every AST walk inside a fixed stack
/// budget and turns deeper input into a parse diagnostic with a location.
pub const MAX_NESTING_DEPTH: usize = 64;

enum ScanFrame {
    String,
    Interp,
    Bracket(u8),
}

/// Reject bracket nesting beyond [`MAX_NESTING_DEPTH`] before the grammar
/// parser recurses into it. Template strings are scanned so bracketed code
/// inside `{...}` interpolation counts, while literal text and comments do not.
fn check_nesting_depth(source: &str) -> Result<(), ParseError> {
    let bytes = source.as_bytes();
    let mut stack: Vec<ScanFrame> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    let mut in_comment = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }

        if matches!(stack.last(), Some(ScanFrame::String)) {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                stack.pop();
            } else if b == b'{' {
                stack.push(ScanFrame::Interp);
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(nesting_depth_error(i));
                }
            }
            i += 1;
            continue;
        }

        match b {
            b'#' => in_comment = true,
            b'"' => stack.push(ScanFrame::String),
            b'(' | b'[' | b'{' => {
                stack.push(ScanFrame::Bracket(b));
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(nesting_depth_error(i));
                }
            }
            b')' | b']' | b'}' => {
                let closes_frame = matches!(
                    (stack.last(), b),
                    (Some(ScanFrame::Bracket(b'(')), b')')
                        | (Some(ScanFrame::Bracket(b'[')), b']')
                        | (Some(ScanFrame::Bracket(b'{')), b'}')
                        | (Some(ScanFrame::Interp), b'}')
                );
                if closes_frame {
                    stack.pop();
                    depth = depth.saturating_sub(1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

fn nesting_depth_error(offset: usize) -> ParseError {
    ParseError::Syntax {
        message: format!("expression nesting exceeds the maximum depth of {MAX_NESTING_DEPTH}"),
        span_start: offset,
        span_end: offset + 1,
    }
}
