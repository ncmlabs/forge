// FORGE emit checker — issue #532.
//
// E165: an `emit` written in `fn main` — the `emit` statement or a session
// hook's `-> emit`. The runtime only carries an event bus inside agent handlers
// and endpoints (`emit_precomputed`/`emit_session_hook` in
// `src/runtime/executor.rs`), so a `fn main` emit can never run. Tasks and
// flows are deliberately not flagged: a task called from an agent handler
// emits correctly at runtime, so rejecting it would reject working programs.

use crate::ast::*;
use crate::diagnostic::Diagnostic;

const RESERVED_HELP: &str =
    "the runtime publishes this event; subscribe to it, or declare another event name";

/// How to place an emit that works (#532). Verified against a `system` run:
/// the system subscribes every agent before any `on start` runs (#545), so a
/// start handler's emit reaches the whole system — it starts a chain.
const HELP: &str = "emit from an agent's `on` handler or from an endpoint; an `on start` handler starts a chain when the program runs";

/// Run the emit checker over the program: `emit` in `fn main` is E165,
/// reserved warden event declarations/emits are E166, handlers for those events
/// must match their schema (E167), and handler parameters for a declared event
/// must name its fields with matching types (E169).
pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let declared_events: std::collections::HashMap<&str, &EventDecl> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Event(event) => Some((event.name.node.as_str(), event)),
            _ => None,
        })
        .collect();
    let spawn_schedules = spawn_schedule_names(program);
    let mut diagnostics = Vec::new();
    for item in &program.items {
        match &item.node {
            TopLevel::FnMain(main) => check_stmts(&main.body, file, &mut diagnostics),
            TopLevel::Event(event) => {
                if let Some(diag) = reserved_event_diagnostic(&event.name, file) {
                    diagnostics.push(diag);
                }
            }
            TopLevel::Agent(agent) => {
                for handler in &agent.handlers {
                    check_handler_schema(
                        &handler.node,
                        &declared_events,
                        &spawn_schedules,
                        file,
                        &mut diagnostics,
                    );
                }
            }
            _ => {}
        }
    }
    diagnostics
}

/// E166 — a reserved warden event name, whether declared or emitted.
/// `name` is the event-name token, so the caret lands on the offending name.
pub fn reserved_event_diagnostic(name: &Spanned<String>, file: &str) -> Option<Diagnostic> {
    reserved_event_fields(&name.node)?;
    Some(
        Diagnostic::error(
            "E166",
            file,
            format!(
                "`{}` is a reserved warden event published by the runtime",
                name.node
            ),
            name.span.start..name.span.end,
            "reserved event name",
        )
        .with_help(RESERVED_HELP),
    )
}

fn type_label(type_name: &TypeName) -> String {
    match type_name {
        TypeName::Text => "Text".to_string(),
        TypeName::Number => "Number".to_string(),
        TypeName::Bool => "Bool".to_string(),
        TypeName::Custom(name) => name.clone(),
        TypeName::Array(inner, Some(size)) => format!("{}[{}]", type_label(inner), size),
        TypeName::Array(inner, None) => format!("{}[]", type_label(inner)),
        other => format!("{other:?}"),
    }
}

/// E167/E169 — a handler's parameters must name fields of its event with the
/// field's type and no repeated name. A return type annotation is allowed.
fn check_handler_schema(
    handler: &OnHandler,
    declared_events: &std::collections::HashMap<&str, &EventDecl>,
    spawn_schedules: &std::collections::HashSet<&str>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let event = &handler.event.node;
    let (schema, code, allow_runtime_args): (Vec<(&str, TypeName)>, &'static str, bool) =
        if let Some(schema) = reserved_event_fields(event) {
            (schema.to_vec(), "E167", false)
        } else if let Some(event_decl) = declared_events.get(event.as_str()) {
            let mut schema: Vec<(&str, TypeName)> = event_decl
                .fields
                .iter()
                .map(|field| (field.node.name.as_str(), field.node.type_name.node.clone()))
                .collect();
            for (name, ty) in runtime_event_fields(event, spawn_schedules) {
                if !schema.iter().any(|(existing, _)| *existing == name) {
                    schema.push((name, ty));
                }
            }
            (schema, "E169", true)
        } else {
            return;
        };
    check_handler_params(
        handler,
        &schema,
        code,
        allow_runtime_args,
        file,
        diagnostics,
    );
}

fn check_handler_params(
    handler: &OnHandler,
    schema: &[(&str, TypeName)],
    code: &'static str,
    allow_runtime_args: bool,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let event = &handler.event.node;
    let field_list = schema
        .iter()
        .map(|(name, ty)| format!("{name}: {}", type_label(ty)))
        .collect::<Vec<_>>()
        .join(", ");
    let help = if code == "E169" {
        format!(
            "valid fields: {field_list}; declare the field in `event {event}`, or remove the parameter"
        )
    } else {
        format!("valid fields: {field_list}")
    };

    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for param in &handler.params {
        let span = param.span.start..param.span.end;
        let expected = schema
            .iter()
            .find(|(name, _)| *name == param.node.name.as_str());
        if !seen.insert(param.node.name.as_str()) {
            let message = match expected {
                Some((_, expected_type)) => format!(
                    "handler `on {event}` repeats parameter `{}`; the schema field `{}` has type {}",
                    param.node.name,
                    param.node.name,
                    type_label(expected_type)
                ),
                None => format!(
                    "handler `on {event}` repeats parameter `{}`",
                    param.node.name
                ),
            };
            diagnostics.push(
                Diagnostic::error(code, file, message, span, "duplicate parameter")
                    .with_help(help.clone()),
            );
            continue;
        }
        match expected {
            Some((_, expected_type)) => {
                let expected_label = type_label(expected_type);
                if param.node.type_name.node != *expected_type {
                    diagnostics.push(
                        Diagnostic::error(
                            code,
                            file,
                            format!(
                                "handler `on {event}` parameter `{}` has type {} but the event schema requires {expected_label}",
                                param.node.name,
                                type_label(&param.node.type_name.node)
                            ),
                            span,
                            "wrong parameter type",
                        )
                        .with_help(help.clone()),
                    );
                }
            }
            None if allow_runtime_args
                && (is_event_arg_name(&param.node.name) || is_pool_arg_name(&param.node.name)) => {}
            None => diagnostics.push(
                Diagnostic::error(
                    code,
                    file,
                    format!(
                        "handler `on {event}` parameter `{}` is not a field of the event schema; expected one of: {field_list}",
                        param.node.name,
                    ),
                    span,
                    "unknown parameter",
                )
                .with_help(help.clone()),
            ),
        }
    }
}

fn check_stmts(stmts: &[Spanned<Stmt>], file: &str, diagnostics: &mut Vec<Diagnostic>) {
    for stmt in stmts {
        check_stmt(stmt, file, diagnostics);
    }
}

fn check_stmt(stmt: &Spanned<Stmt>, file: &str, diagnostics: &mut Vec<Diagnostic>) {
    match &stmt.node {
        Stmt::Emit(event, _) => {
            if reserved_event_fields(&event.node).is_none() {
                diagnostics.push(emit_in_main(event, file));
            }
        }
        // A session's `-> emit` hook runs on the executor that created the
        // session — in `fn main`, the bus-less one. The statement slots that
        // can hold a session expression.
        Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) | Stmt::Give(expr, _) => {
            check_session_hooks(expr, file, diagnostics)
        }
        // Recurse into nested statement bodies.
        Stmt::IfElse(ie) => {
            check_stmts(&ie.then_body, file, diagnostics);
            for (_, body) in &ie.else_ifs {
                check_stmts(body, file, diagnostics);
            }
            if let Some(ref body) = ie.else_body {
                check_stmts(body, file, diagnostics);
            }
        }
        Stmt::For(f) => check_stmts(&f.body, file, diagnostics),
        Stmt::When(w) => {
            for clause in &w.clauses {
                check_stmt(&clause.node.body, file, diagnostics);
            }
            if let Some(else_clause) = &w.else_body {
                check_stmt(&else_clause.node.body, file, diagnostics);
            }
        }
        Stmt::Match(m) => {
            for arm in &m.arms {
                check_stmt(&arm.node.body, file, diagnostics);
            }
        }
        _ => {}
    }
}

/// E165 — the event name is the span, so the caret lands on what cannot be
/// published.
fn emit_in_main(event: &Spanned<String>, file: &str) -> Diagnostic {
    Diagnostic::error(
        "E165",
        file,
        "`emit` needs an agent: `fn main` has no event bus",
        event.span.start..event.span.end,
        "emitted from fn main",
    )
    .with_help(HELP)
}

/// E165 — a session hook (`on progress -> emit ...` / `on complete -> emit ...`)
/// created in `fn main` emits on the bus-less executor, so it gets the same
/// diagnostic as an `emit` statement.
fn check_session_hooks(expr: &Spanned<Expr>, file: &str, diagnostics: &mut Vec<Diagnostic>) {
    let Expr::Session(session) = &expr.node else {
        return;
    };
    for hook in [&session.on_progress, &session.on_complete]
        .into_iter()
        .flatten()
    {
        if reserved_event_fields(&hook.node.event.node).is_none() {
            diagnostics.push(emit_in_main(&hook.node.event, file));
        }
    }
}

/// Visit every `emit` statement and every session `-> emit` hook in the
/// program, including hooks nested inside expressions.
pub fn for_each_emit(
    program: &Program,
    mut visit: impl FnMut(&Spanned<String>, &[Spanned<CallArg>]),
) {
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                match &d.body.node {
                    TaskBody::Do(stmts) => visit_stmts_emits(stmts, &mut visit),
                    TaskBody::Is(expr) => visit_expr_emits(expr, &mut visit),
                }
                if let Some(stmts) = &d.if_fails {
                    visit_stmts_emits(stmts, &mut visit);
                }
            }
            TopLevel::Pure(d) => visit_stmts_emits(&d.body, &mut visit),
            TopLevel::Flow(d) => {
                for stage in &d.stages {
                    visit_stmts_emits(&stage.node.body, &mut visit);
                }
            }
            TopLevel::Agent(d) => {
                if let Some(knowledge) = &d.knowledge {
                    visit_expr_emits(&knowledge.node.store_path, &mut visit);
                    if let Some(project_id) = &knowledge.node.project_id {
                        visit_expr_emits(project_id, &mut visit);
                    }
                }
                for schedule in &d.schedules {
                    if let Some(prompt) = &schedule.node.prompt {
                        visit_expr_emits(prompt, &mut visit);
                    }
                }
                for handler in &d.handlers {
                    for requires in &handler.node.requires {
                        visit_expr_emits(&requires.node.condition, &mut visit);
                        if let Some(on_fail) = &requires.node.on_fail {
                            if let FailPolicy::Give(expr) = &on_fail.node {
                                visit_expr_emits(expr, &mut visit);
                            }
                        }
                    }
                    visit_stmts_emits(&handler.node.body, &mut visit);
                }
                for subscription in &d.subscriptions {
                    if let Some(filter) = &subscription.node.filter {
                        visit_expr_emits(filter, &mut visit);
                    }
                }
                if let Some(stuck) = &d.stuck_policy {
                    visit_stmts_emits(&stuck.node.body, &mut visit);
                }
            }
            TopLevel::Endpoint(d) => visit_stmts_emits(&d.body, &mut visit),
            TopLevel::FnMain(d) => visit_stmts_emits(&d.body, &mut visit),
            TopLevel::States(d) => {
                for transition in &d.transitions {
                    if let Some(condition) = &transition.node.condition {
                        visit_expr_emits(condition, &mut visit);
                    }
                }
            }
            TopLevel::System(d) => {
                for wire in &d.wiring {
                    visit_expr_emits(wire, &mut visit);
                }
            }
            TopLevel::Import(d) => visit_expr_emits(&d.source, &mut visit),
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::Contract(_)
            | TopLevel::Event(_)
            | TopLevel::TypeDef(_) => {}
        }
    }
}

fn visit_stmts_emits(
    stmts: &[Spanned<Stmt>],
    visit: &mut impl FnMut(&Spanned<String>, &[Spanned<CallArg>]),
) {
    for stmt in stmts {
        visit_stmt_emits(stmt, visit);
    }
}

fn visit_stmt_emits(
    stmt: &Spanned<Stmt>,
    visit: &mut impl FnMut(&Spanned<String>, &[Spanned<CallArg>]),
) {
    match &stmt.node {
        Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
            visit_expr_emits(expr, visit);
        }
        Stmt::Give(expr, metas) => {
            visit_expr_emits(expr, visit);
            for meta in metas {
                visit_expr_emits(&meta.node.value, visit);
            }
        }
        Stmt::MemoryUpdate(_, index, value) => {
            if let Some(index) = index {
                visit_expr_emits(index, visit);
            }
            visit_expr_emits(value, visit);
        }
        Stmt::Emit(name, args) => {
            visit(name, args);
            for arg in args {
                visit_expr_emits(&arg.node.value, visit);
            }
        }
        Stmt::Forward(src, dst) => {
            visit_expr_emits(src, visit);
            visit_expr_emits(dst, visit);
        }
        Stmt::Learn(source, category) => {
            match &source.node {
                LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                    visit_expr_emits(expr, visit);
                }
                LearnSource::FromInteraction(args) => {
                    for arg in args {
                        visit_expr_emits(&arg.node.value, visit);
                    }
                }
            }
            if let Some(category) = category {
                visit_expr_emits(category, visit);
            }
        }
        Stmt::Match(m) => {
            visit_expr_emits(&m.subject, visit);
            for arm in &m.arms {
                visit_stmt_emits(&arm.node.body, visit);
            }
        }
        Stmt::IfElse(ie) => {
            visit_expr_emits(&ie.condition, visit);
            visit_stmts_emits(&ie.then_body, visit);
            for (cond, body) in &ie.else_ifs {
                visit_expr_emits(cond, visit);
                visit_stmts_emits(body, visit);
            }
            if let Some(body) = &ie.else_body {
                visit_stmts_emits(body, visit);
            }
        }
        Stmt::For(f) => {
            visit_expr_emits(&f.iterable, visit);
            visit_stmts_emits(&f.body, visit);
        }
        Stmt::When(w) => {
            for clause in &w.clauses {
                visit_stmt_emits(&clause.node.body, visit);
            }
            if let Some(else_clause) = &w.else_body {
                visit_stmt_emits(&else_clause.node.body, visit);
            }
        }
        Stmt::StartTimer { context, .. } | Stmt::CancelTimer { context, .. } => {
            if let Some(context) = context {
                visit_expr_emits(context, visit);
            }
        }
        Stmt::Retire(retire) => {
            if let Some(target) = &retire.target {
                visit_expr_emits(target, visit);
            }
            if let Some(path) = &retire.knowledge_export {
                visit_expr_emits(path, visit);
            }
        }
        Stmt::Spawn(spawn) => {
            if let Some(alias) = &spawn.alias {
                visit_expr_emits(alias, visit);
            }
            for option in &spawn.options {
                if let Some(expr) = spawn_option_expr(&option.node) {
                    visit_expr_emits(expr, visit);
                }
            }
        }
        Stmt::Escalate(_) | Stmt::TransitionTo(_) | Stmt::ResetTimer(_) => {}
    }
}

fn visit_expr_emits(
    expr: &Spanned<Expr>,
    visit: &mut impl FnMut(&Spanned<String>, &[Spanned<CallArg>]),
) {
    if let Expr::Session(session) = &expr.node {
        for hook in [&session.on_progress, &session.on_complete]
            .into_iter()
            .flatten()
        {
            visit(&hook.node.event, &hook.node.args);
        }
    }
    crate::checker::command_gate_checker::walk_children(expr, &mut |child| {
        visit_expr_emits(child, visit);
    });
}

fn spawn_option_expr(option: &SpawnOption) -> Option<&Spanned<Expr>> {
    match option {
        SpawnOption::ConfidenceCap(e)
        | SpawnOption::MemoryInit(_, e)
        | SpawnOption::KnowledgeFilter(e) => Some(e),
        SpawnOption::Isolate(config) => Some(&config.branch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn codes(src: &str) -> Vec<&'static str> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
            .iter()
            .map(|d| d.code)
            .collect()
    }

    #[test]
    fn emit_in_main_is_e165() {
        let src = "fn main\n  emit Kickoff(topic: \"hello\")\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E165");
        assert_eq!(
            ds[0].message,
            "`emit` needs an agent: `fn main` has no event bus"
        );
        assert_eq!(ds[0].label, "emitted from fn main");
        // The span covers the event name, not the whole statement.
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "Kickoff");
        assert_eq!(ds[0].help.as_deref(), Some(HELP));
    }

    #[test]
    fn emit_nested_in_main_is_e165() {
        // Every nested statement body `fn main` can hold. `fn main` statements
        // sit at i1, so nested if/for/match bodies sit at i3 and an `else` at
        // i2 (grammar/forge.pest).
        let cases = [
            ("if", "fn main\n  if true\n      emit Kickoff(topic: \"a\")\n"),
            (
                "else",
                "fn main\n  if false\n      say \"no\"\n    else\n      emit Kickoff(topic: \"a\")\n",
            ),
            (
                "else if",
                "fn main\n  if false\n      say \"no\"\n    else if true\n      emit Kickoff(topic: \"a\")\n",
            ),
            (
                "for",
                "fn main\n  for x in [\"a\"]\n      emit Kickoff(topic: x)\n",
            ),
            (
                "when",
                "fn main\n  done = true\n  when done.sure -> emit Kickoff(topic: \"a\")\n",
            ),
            (
                "when else",
                "fn main\n  done = true\n  when done.sure -> say \"no\"\n    else -> emit Kickoff(topic: \"a\")\n",
            ),
            (
                "match arm",
                "fn main\n  match \"a\"\n      _ -> emit Kickoff(topic: \"a\")\n",
            ),
        ];
        for (name, src) in cases {
            assert_eq!(codes(src), vec!["E165"], "{name}: {src}");
        }
    }

    #[test]
    fn session_hook_emit_in_main_is_e165() {
        // A session hook's `-> emit` runs on the executor that created the
        // session; in `fn main` that executor has no bus.
        let cases = [
            (
                "on complete",
                "fn main\n  result = session \"helper\" agent \"x\" prompt \"hi\" on complete -> emit Kickoff(topic: \"a\")\n  say result\n",
            ),
            (
                "on progress",
                "fn main\n  result = session \"helper\" agent \"x\" prompt \"hi\" on progress -> emit Kickoff(topic: \"a\")\n  say result\n",
            ),
        ];
        for (name, src) in cases {
            assert_eq!(codes(src), vec!["E165"], "{name}: {src}");
        }
        // Same message, span and help as the statement form.
        let src = "fn main\n  result = session \"helper\" agent \"x\" prompt \"hi\" on complete -> emit Kickoff(topic: \"a\")\n  say result\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(
            ds[0].message,
            "`emit` needs an agent: `fn main` has no event bus"
        );
        assert_eq!(ds[0].label, "emitted from fn main");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "Kickoff");
        assert_eq!(ds[0].help.as_deref(), Some(HELP));
    }

    #[test]
    fn session_hook_emit_outside_main_is_not_e165() {
        let cases = [
            (
                "agent handler",
                "agent a\n  on go(topic: Text)\n    result = session \"helper\" agent \"x\" prompt \"hi\" on complete -> emit Kickoff(topic: topic)\n    say result\n",
            ),
            (
                "task",
                "task go\n  needs topic: Text\n  gives Text\n  do\n    result = session \"helper\" agent \"x\" prompt \"hi\" on progress -> emit Kickoff(topic: topic)\n    give result\n",
            ),
        ];
        for (name, src) in cases {
            assert_eq!(codes(src), Vec::<&str>::new(), "{name}: {src}");
        }
    }

    #[test]
    fn emit_outside_main_is_not_e165() {
        // Agents, endpoints, tasks and flows all have a runtime context for
        // emit — a task called from an agent handler emits correctly.
        let cases = [
            (
                "agent handler",
                "event Kickoff\n  topic: Text\n\nagent a\n  on go(topic: Text)\n    emit Kickoff(topic: topic)\n",
            ),
            (
                "endpoint",
                "#! boundary: server\n\nevent Kickoff\n  topic: Text\n\nendpoint go(topic: Text) -> Text\n  emit Kickoff(topic: topic)\n  give \"ok\"\n",
            ),
            (
                "task",
                "event Kickoff\n  topic: Text\n\ntask go\n  needs topic: Text\n  gives Text\n  do\n    emit Kickoff(topic: topic)\n    give \"ok\"\n",
            ),
            (
                "flow stage",
                "event Kickoff\n  topic: Text\n\nflow go\n  needs topic: Text\n  gives Text\n  stage s\n    emit Kickoff(topic: topic)\n    give \"ok\"\n",
            ),
        ];
        for (name, src) in cases {
            assert_eq!(codes(src), Vec::<&str>::new(), "{name}: {src}");
        }
    }

    // ── E166 — reserved warden event names ─────────────────────────

    #[test]
    fn declaring_a_reserved_warden_event_is_e166() {
        let src = "event WardenRestarted\n  warden_name: Text\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E166");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
        assert_eq!(
            ds[0].help.as_deref(),
            Some(
                "the runtime publishes this event; subscribe to it, or declare another event name"
            )
        );
    }

    #[test]
    fn reserved_emit_in_main_is_e166_not_e165() {
        let src = "fn main\n  emit WardenRestarted(warden_name: \"x\")\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            crate::checker::check_all(&program, "test.forge")
        };
        let codes: Vec<&str> = ds.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E166"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
    }

    // ── E167 — reserved event handler schema ───────────────────────

    #[test]
    fn reserved_handler_rejects_unknown_parameter() {
        let src = "agent a\n  on WardenRestarted(bogus: Text)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E167");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "bogus: Text");
        assert!(ds[0].message.contains("bogus"), "{:?}", ds[0].message);
        assert!(
            ds[0].help.as_deref().unwrap().contains("warden_name: Text"),
            "{:?}",
            ds[0].help
        );
    }

    #[test]
    fn reserved_handler_rejects_wrong_parameter_type() {
        let src = "agent a\n  on WardenEscalated(attempt: Text)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E167");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "attempt: Text");
        assert!(ds[0].message.contains("attempt"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("Number"), "{:?}", ds[0].message);
        assert!(
            ds[0].help.as_deref().unwrap().contains("terminal: Bool"),
            "{:?}",
            ds[0].help
        );
    }

    #[test]
    fn reserved_handler_rejects_duplicate_parameter() {
        let src =
            "agent a\n  on WardenRestarted(warden_name: Text, warden_name: Text)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E167");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "warden_name: Text");
        assert!(ds[0].message.contains("repeats"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("warden_name"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("Text"), "{:?}", ds[0].message);
    }

    #[test]
    fn reserved_handlers_accept_return_types() {
        let src = "agent a\n  on WardenRestarted(warden_name: Text): Text\n    say \"x\"\n\nagent b\n  on WardenEscalated(terminal: Bool): Bool\n    say \"y\"\n";
        let program = parse(src).expect("parse failed");
        let ds = check(&program, "test.forge");
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn reserved_handler_accepts_full_field_list() {
        let src = "agent a\n  on WardenRestarted(warden_name: Text, agent_name: Text, instance_id: Text, previous_instance_id: Text, attempt: Number, cause: Text, retry_count: Number)\n    say \"x\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        });
    }

    #[test]
    fn reserved_handler_accepts_subset_in_another_order() {
        let src =
            "agent a\n  on WardenEscalated(terminal: Bool, warden_name: Text)\n    say \"x\"\n";
        assert_eq!(codes(src), Vec::<&str>::new());
    }

    #[test]
    fn reserved_handler_accepts_no_parameters() {
        let src = "agent a\n  on WardenEscalated\n    say \"x\"\n";
        assert_eq!(codes(src), Vec::<&str>::new());
    }

    #[test]
    fn ordinary_event_and_handler_are_not_flagged() {
        let src =
            "event Kickoff\n  topic: Text\n\nagent a\n  on Kickoff(topic: Text)\n    say \"x\"\n";
        assert_eq!(codes(src), Vec::<&str>::new());
    }

    #[test]
    fn subscribing_to_reserved_event_without_declaration_is_accepted() {
        let src = "agent a\n  subscribe WardenRestarted\n  on start\n    say \"x\"\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert!(ds.is_empty(), "{ds:?}");
    }

    // ── E169 — handler parameters against a declared event ─────────

    #[test]
    fn declared_event_handler_rejects_unknown_parameter() {
        let src = "event Ping\n  n: Number\n\nagent worker\n  subscribe Ping\n  on Ping(other: Text)\n    say \"got {other}\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E169");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "other: Text");
        assert!(ds[0].message.contains("Ping"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("other"), "{:?}", ds[0].message);
        let help = ds[0].help.as_deref().unwrap();
        assert!(help.contains("n: Number"), "{help:?}");
        assert!(
            help.contains("declare the field in `event Ping`"),
            "{help:?}"
        );
        assert!(help.contains("remove the parameter"), "{help:?}");
    }

    #[test]
    fn declared_event_handler_rejects_wrong_parameter_type() {
        let src = "event Ping\n  n: Number\n\nagent worker\n  on Ping(n: Text)\n    say n\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E169");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "n: Text");
        assert!(ds[0].message.contains("Ping"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains('n'), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("Number"), "{:?}", ds[0].message);
        assert!(
            ds[0].help.as_deref().unwrap().contains("n: Number"),
            "{:?}",
            ds[0].help
        );
    }

    #[test]
    fn declared_event_handler_reports_one_error_per_parameter() {
        let src = "event Ping\n  n: Number\n\nagent a\n  on Ping(unknown: Text, n: Text, extra: Bool)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 3, "{ds:?}");
        assert!(ds.iter().all(|d| d.code == "E169"), "{ds:?}");
        let spans: Vec<&str> = ds.iter().map(|d| &src[d.span.start..d.span.end]).collect();
        assert_eq!(spans, vec!["unknown: Text", "n: Text", "extra: Bool"]);
    }

    #[test]
    fn declared_event_handler_accepts_subset_in_any_order_and_return_types() {
        let src = "event Ping\n  n: Number\n  label: Text\n  ok: Bool\n\nagent a\n  on Ping(ok: Bool, n: Number): Text\n    give \"x\"\n\nagent b\n  on Ping\n    say \"x\"\n";
        assert_eq!(codes(src), Vec::<&str>::new());
    }

    #[test]
    fn declared_event_handler_checks_custom_and_array_types() {
        let src = "type Item\n  id: Text\n\nevent Box\n  items: Item[]\n  one: Item\n\nagent a\n  on Box(items: Item[], one: Item)\n    say \"ok\"\n\nagent b\n  on Box(items: Text)\n    say \"bad\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(codes(src), vec!["E169"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "items: Text");
        let help = ds[0].help.as_deref().unwrap();
        assert!(help.contains("items: Item[]"), "{help:?}");
        assert!(help.contains("one: Item"), "{help:?}");
    }

    #[test]
    fn undeclared_event_handlers_with_parameters_are_not_checked() {
        let cases = [
            (
                "start",
                "agent a\n  on start(who: Text)\n    say who\n",
            ),
            (
                "timer",
                "agent a\n  timer beat: 5s\n  on beat.expired(item: Text)\n    say item\n",
            ),
            (
                "pool handler",
                "agent worker\n  on run(input: Text)\n    say input\n\npool p\n  workers: worker * 1\n  strategy: all\n",
            ),
            (
                "dispatch handler",
                "agent a\n  on greet(who: Text)\n    say who\n",
            ),
            (
                "undeclared name beside a declared event",
                "event Ping\n  n: Number\n\nagent a\n  on send(x: Text)\n    say x\n",
            ),
        ];
        for (label, src) in cases {
            assert_eq!(codes(src), Vec::<&str>::new(), "{label}: {src}");
        }
    }

    #[test]
    fn declared_event_handler_is_checked_however_the_event_arrives() {
        let cases = [
            (
                "subscribe",
                "event Ping\n  n: Number\n\nagent a\n  subscribe Ping\n  on Ping(bad: Text)\n    say bad\n",
            ),
            (
                "schedule",
                "event Ping\n  n: Number\n\nagent a\n  schedule s\n    when: every 1h\n    mode: spawn\n    emit: Ping\n  on Ping(bad: Text)\n    say bad\n",
            ),
            (
                "webhook",
                "event Ping\n  n: Number\n\nagent a\n  webhook hook\n    mode: wake\n    emit: Ping\n  on Ping(bad: Text)\n    say bad\n",
            ),
            (
                "correlate",
                "event Ping\n  n: Number\n\nagent a\n  memory persistent\n    n: Number\n  correlate on Ping.n\n    mode: wake\n    emit: Ping\n  on Ping(bad: Text)\n    say bad\n",
            ),
        ];
        for (label, src) in cases {
            assert_eq!(codes(src), vec!["E169"], "{label}: {src}");
        }
    }

    #[test]
    fn reserved_event_handler_stays_e167_when_the_name_is_declared() {
        let src = "event WardenRestarted\n  warden_name: Text\n\nagent a\n  on WardenRestarted(bogus: Text)\n    say \"x\"\n";
        let program = parse(src).expect("parse failed");
        let ds = check(&program, "test.forge");
        let codes: Vec<&str> = ds.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E166", "E167"], "{ds:?}");
        assert!(ds.iter().all(|d| d.code != "E169"), "{ds:?}");
    }

    #[test]
    fn declared_event_handler_reports_duplicate_parameters() {
        let src =
            "event Ping\n  n: Number\n\nagent a\n  on Ping(n: Number, n: Number)\n    say n\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E169");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "n: Number");
        assert!(ds[0].message.contains("repeats"), "{:?}", ds[0].message);
        assert_eq!(
            ds[0].span.start,
            src.rfind("n: Number").unwrap(),
            "duplicate must point at the repeated parameter: {ds:?}"
        );
    }

    #[test]
    fn declared_event_handler_reports_type_then_repetition_for_repeated_wrong_type() {
        let src = "event Ping\n  n: Number\n\nagent a\n  on Ping(n: Text, n: Text)\n    say n\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert!(ds.iter().all(|d| d.code == "E169"), "{ds:?}");
        assert_eq!(ds[0].label, "wrong parameter type");
        assert!(
            ds[0].message.contains("has type Text"),
            "{:?}",
            ds[0].message
        );
        assert_eq!(ds[1].label, "duplicate parameter");
        assert!(ds[1].message.contains("repeats"), "{:?}", ds[1].message);
        assert_eq!(&src[ds[1].span.start..ds[1].span.end], "n: Text");
    }

    #[test]
    fn reserved_handler_reports_only_repetition_for_repeated_wrong_type() {
        let src = "agent a\n  on WardenRestarted(warden_name: Number, warden_name: Number)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            check(&program, "test.forge")
        };
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert!(ds.iter().all(|d| d.code == "E167"), "{ds:?}");
        assert_eq!(ds[0].label, "wrong parameter type");
        assert!(
            ds[0].message.contains("has type Number"),
            "{:?}",
            ds[0].message
        );
        assert_eq!(ds[1].label, "duplicate parameter");
        assert!(ds[1].message.contains("repeats"), "{:?}", ds[1].message);
    }

    #[test]
    fn declared_event_handler_allows_schedule_spawn_prompt() {
        let src = "event Wake\n  n: Number\n\nagent a\n  schedule Wake\n    when: every 1h\n    mode: spawn\n    prompt: \"go\"\n  on Wake(prompt: Text, n: Number)\n    say prompt\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn declared_event_handler_rejects_wrong_schedule_prompt_type() {
        let src = "event Wake\n  n: Number\n\nagent a\n  schedule Wake\n    when: every 1h\n    mode: spawn\n    prompt: \"go\"\n  on Wake(prompt: Number)\n    say \"x\"\n";
        let ds = {
            let program = parse(src).expect("parse failed");
            crate::checker::check_all(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E169");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "prompt: Number");
        assert!(ds[0].message.contains("Text"), "{:?}", ds[0].message);
        assert!(
            ds[0].help.as_deref().unwrap().contains("prompt: Text"),
            "{:?}",
            ds[0].help
        );
    }

    #[test]
    fn declared_event_handler_allows_approval_response_runtime_fields() {
        let src = "event ApprovalResponse\n  note: Text\n\nagent approver\n  on ApprovalResponse(request_id: Text, approved: Bool, comment: Text, note: Text)\n    say \"ok\"\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert!(ds.is_empty(), "{ds:?}");

        let wrong = "event ApprovalResponse\n  note: Text\n\nagent approver\n  on ApprovalResponse(approved: Text)\n    say \"x\"\n";
        let ds = {
            let program = parse(wrong).expect("parse failed");
            crate::checker::check_all(&program, "test.forge")
        };
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E169");
        assert!(ds[0].message.contains("Bool"), "{:?}", ds[0].message);
    }

    #[test]
    fn declared_event_handler_allows_positional_arg_names_with_any_type() {
        let src = "event Work\n  n: Text\n\nagent worker\n  on Work(arg0: Number, arg_1: Bool, n: Text)\n    say \"ok\"\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn pool_handler_for_declared_event_is_checked() {
        let src = "event Work\n  n: Text\n\nagent worker\n  on Work(bad: Text)\n    say bad\n\npool p\n  workers: worker * 1\n  strategy: all\n\nfn main\n  p.send(\"Work\", \"hi\")\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec!["E169"],
            "{ds:?}"
        );
    }

    #[test]
    fn webhook_handler_parameter_must_be_declared() {
        let src = "event Order\n  id: Text\n\nagent a\n  webhook hook\n    mode: wake\n    emit: Order\n  subscribe Order\n  on Order(note: Text)\n    say note\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec!["E169"],
            "{ds:?}"
        );
    }

    #[test]
    fn emit_with_undeclared_field_is_e169_in_handler() {
        let src = "event Order\n  id: Text\n\nagent a\n  subscribe Order\n  on Order(note: Text)\n    say note\n\nagent b\n  on start\n    emit Order(id: \"1\", note: \"n\")\n\nsystem s\n  use\n    a: a\n    b: b\n";
        let program = parse(src).expect("parse failed");
        let ds = crate::checker::check_all(&program, "test.forge");
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec!["E169"],
            "{ds:?}"
        );
    }
}
