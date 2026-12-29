// FORGE resolution checker — issue #496.
//
// E160: a plain call target that resolves to nothing.
// E161: a constructor pattern that can never match the scrutinee.
// E162: a tag pattern whose case differs from the known tag.
// E163: `{!expr}` raw interpolation, removed in v0.3 (#485).
// E164: the `Html` type, removed in v0.3 (#485).
// E168: a plain name that is read before any path can bind it.
//
// Scrutinees with unknown value sets are never flagged: the checker only
// reasons about values it can prove statically (classify labels, all-literal
// `give`s, and records built by a declared type constructor).

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diagnostic::Diagnostic;

/// Bare `Call` targets the runtime dispatches itself — see `Expr::Call` in
/// `src/runtime/executor.rs`.
pub const BUILTIN_CALLS: &[&str] = &["winning_lines"];

/// Capability / skill namespace receivers the runtime resolves before looking
/// them up in `Env` (see `Expr::MethodCall` in `src/runtime/executor.rs`).
const RUNTIME_NAMESPACES: &[&str] = &[
    "command",
    "data",
    "env",
    "file",
    "json",
    "knowledge",
    "llm",
    "proc",
    "skill",
    "text",
    "toml",
    "web",
];

/// Built-in type names (grammar `builtin_type`) a pattern may legitimately name.
pub const BUILTIN_TYPES: &[&str] = &[
    "AgentResult",
    "Bool",
    "Classification",
    "Conversation",
    "Failure",
    "Headers",
    "Intent",
    "Number",
    "Profile",
    "Report",
    "Request",
    "Response",
    "Results",
    "SearchResults",
    "Summary",
    "Text",
];

/// Type names removed from the language, with the help users need (#485).
const REMOVED_TYPES: &[(&str, &str)] = &[(
    "Html",
    "the `Html` type was removed in v0.3: endpoints return `Text` (see CHANGELOG, #485)",
)];

/// Statically known values a scrutinee can hold.
#[derive(Clone)]
enum Values {
    /// Literal text values: `classify ... into [...]` labels, or the `give`s of
    /// a pure/task whose every `give` is a Text literal.
    Literals(Vec<String>),
    /// `_type` tag of a record built by a call to a declared type name.
    Record(String),
}

/// Program-level name index, built once per file.
struct Index {
    /// Names that resolve as a bare call target. Declared names only — the
    /// builtins in [`BUILTIN_CALLS`] are kept separate so a suggestion can
    /// prefer a declaration over a builtin at the same edit distance.
    callable: HashSet<String>,
    /// Declared `type` names plus [`BUILTIN_TYPES`].
    types: HashSet<String>,
    /// Pure/task names whose every `give` is a Text literal → those literals.
    literal_gives: HashMap<String, Vec<String>>,
    /// The file is one source of a multi-file project (it imports a package or
    /// carries a boundary directive), so an unresolved name may be declared in
    /// a sibling source the checker cannot see.
    composed: bool,
    /// `states` declaration name -> every state name in its transitions.
    states: HashMap<String, HashSet<String>>,
    /// Event name -> fields declared on the event or supplied by an `emit`.
    event_fields: HashMap<String, HashSet<String>>,
    /// Event name -> positional `emit` argument count (bound as `arg0..argN`).
    event_arg_counts: HashMap<String, usize>,
    /// Events whose payload fields are arbitrary (webhook bodies).
    dynamic_events: HashSet<String>,
    /// Declared pool names — valid as the receiver of `.send(...)`.
    pools: HashSet<String>,
    /// Every name mentioned in the program, for "did you mean" suggestions.
    candidates: HashSet<String>,
}

impl Index {
    fn build(program: &Program) -> Self {
        let mut index = Self {
            callable: HashSet::new(),
            types: BUILTIN_TYPES.iter().map(|s| s.to_string()).collect(),
            literal_gives: HashMap::new(),
            composed: program.boundary.is_some()
                || program
                    .items
                    .iter()
                    .any(|i| matches!(i.node, TopLevel::Import(_))),
            states: HashMap::new(),
            event_fields: HashMap::new(),
            event_arg_counts: HashMap::new(),
            dynamic_events: HashSet::new(),
            pools: HashSet::new(),
            candidates: RUNTIME_NAMESPACES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };
        for item in &program.items {
            match &item.node {
                TopLevel::Task(d) => {
                    index.callable.insert(d.name.node.clone());
                    index.candidates.insert(d.name.node.clone());
                    if let Some(vals) = task_literal_gives(d) {
                        index.literal_gives.insert(d.name.node.clone(), vals);
                    }
                }
                TopLevel::Pure(d) => {
                    index.callable.insert(d.name.node.clone());
                    index.candidates.insert(d.name.node.clone());
                    if let Some(vals) = literal_gives_in(&d.body) {
                        index.literal_gives.insert(d.name.node.clone(), vals);
                    }
                }
                TopLevel::Flow(d) => {
                    index.callable.insert(d.name.node.clone());
                    index.candidates.insert(d.name.node.clone());
                    for stage in &d.stages {
                        index.candidates.insert(stage.node.name.node.clone());
                    }
                }
                TopLevel::Pool(d) => {
                    index.callable.insert(d.name.node.clone());
                    index.pools.insert(d.name.node.clone());
                    index.candidates.insert(d.name.node.clone());
                }
                TopLevel::TypeDef(d) => {
                    index.types.insert(d.name.node.clone());
                    index.candidates.insert(d.name.node.clone());
                }
                TopLevel::Agent(d) => {
                    index.candidates.insert(d.name.node.clone());
                    for schedule in &d.schedules {
                        index.candidates.insert(schedule.node.name.node.clone());
                        if schedule
                            .node
                            .mode
                            .as_ref()
                            .is_none_or(|m| m.node == ScheduleMode::Spawn)
                        {
                            index
                                .event_fields
                                .entry(schedule.node.name.node.clone())
                                .or_default()
                                .insert("prompt".to_string());
                        }
                    }
                    for webhook in &d.webhooks {
                        if let Some(emit) = &webhook.node.emit {
                            index.dynamic_events.insert(emit.node.clone());
                        }
                    }
                    for handler in &d.handlers {
                        for param in &handler.node.params {
                            index.candidates.insert(param.node.name.clone());
                        }
                    }
                }
                TopLevel::Event(d) => {
                    index.candidates.insert(d.name.node.clone());
                    let fields = index.event_fields.entry(d.name.node.clone()).or_default();
                    for field in &d.fields {
                        fields.insert(field.node.name.clone());
                        index.candidates.insert(field.node.name.clone());
                    }
                }
                TopLevel::States(d) => {
                    index.candidates.insert(d.name.node.clone());
                    let states = index.states.entry(d.name.node.clone()).or_default();
                    for transition in &d.transitions {
                        states.insert(transition.node.from.node.clone());
                        states.insert(transition.node.to.node.clone());
                        index.candidates.insert(transition.node.from.node.clone());
                        index.candidates.insert(transition.node.to.node.clone());
                    }
                }
                TopLevel::Endpoint(d) => {
                    index.candidates.insert(d.name.node.clone());
                }
                TopLevel::Warden(d) => {
                    index.candidates.insert(d.name.node.clone());
                }
                TopLevel::Contract(d) => {
                    index.candidates.insert(d.name.node.clone());
                }
                TopLevel::System(d) => {
                    index.candidates.insert(d.name.node.clone());
                    for binding in &d.bindings {
                        index.candidates.insert(binding.node.alias.clone());
                        index.candidates.insert(binding.node.target.clone());
                    }
                }
                TopLevel::Import(d) => {
                    index.candidates.insert(d.alias.node.clone());
                }
                TopLevel::Use(_) | TopLevel::FnMain(_) => {}
            };
        }
        scan_program(program, &mut index);
        index
    }

    /// `Expr::Call` builds a tagged record for any uppercase name, so an
    /// uppercase call always resolves at runtime.
    fn is_callable(&self, name: &str) -> bool {
        name.starts_with(|c: char| c.is_uppercase())
            || self.callable.contains(name)
            || BUILTIN_CALLS.contains(&name)
    }
}

/// Run the resolution checker over every statement body in `program`.
pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let index = Index::build(program);
    let mut diagnostics = removed_types(program, file);
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                let initial = param_names(&d.needs);
                let mut body_names = initial.clone();
                match &d.body.node {
                    TaskBody::Do(stmts) => {
                        body_names = index.run_body(stmts, initial, true, file, &mut diagnostics);
                    }
                    TaskBody::Is(expr) => {
                        index.run_expr(expr, initial, true, file, &mut diagnostics);
                    }
                }
                if let Some(if_fails) = &d.if_fails {
                    index.run_body(if_fails, body_names, true, file, &mut diagnostics);
                }
            }
            TopLevel::Pure(d) => {
                let initial = param_names(&d.needs);
                index.run_body(&d.body, initial, true, file, &mut diagnostics);
            }
            TopLevel::Flow(d) => {
                let flow_params = param_names(&d.needs);
                for stage in &d.stages {
                    let mut initial = flow_params.clone();
                    for needs in &stage.node.needs {
                        initial.insert(needs.node.stage.clone());
                    }
                    index.run_body(&stage.node.body, initial, true, file, &mut diagnostics);
                }
            }
            TopLevel::Agent(d) => {
                let unknown_lifecycle = d
                    .lifecycle
                    .as_ref()
                    .is_some_and(|lifecycle| !index.states.contains_key(&lifecycle.node));
                let mut agent_names = HashSet::from(["memory".to_string()]);
                if let Some(lifecycle) = &d.lifecycle {
                    if let Some(states) = index.states.get(&lifecycle.node) {
                        agent_names.insert("lifecycle".to_string());
                        agent_names.extend(states.iter().cloned());
                    }
                }
                let mut all_handler_names = agent_names.clone();
                for handler in &d.handlers {
                    let dynamic = unknown_lifecycle
                        || index.dynamic_events.contains(&handler.node.event.node);
                    let mut handler_names = agent_names.clone();
                    for param in &handler.node.params {
                        handler_names.insert(param.node.name.clone());
                    }
                    index.add_event_bindings(&handler.node.event.node, &mut handler_names);
                    if handler.node.event.node == "start" {
                        handler_names.remove("event");
                    }
                    if handler.node.event.node.ends_with(".expired") {
                        handler_names.remove("event");
                    }
                    if handler.node.event.node.ends_with(".expired")
                        && handler.node.params.is_empty()
                    {
                        handler_names.insert("context".to_string());
                    }
                    all_handler_names.extend(handler_names.iter().cloned());

                    let mut reported = HashSet::new();
                    let required_names = handler_names.clone();
                    for requires in &handler.node.requires {
                        index.run_expr_with(
                            &requires.node.condition,
                            &required_names,
                            &mut reported,
                            !dynamic,
                            file,
                            &mut diagnostics,
                        );
                        if let Some(on_fail) = &requires.node.on_fail {
                            if let FailPolicy::Give(expr) = &on_fail.node {
                                index.run_expr_with(
                                    expr,
                                    &required_names,
                                    &mut reported,
                                    !dynamic,
                                    file,
                                    &mut diagnostics,
                                );
                            }
                        }
                    }
                    let mut names = handler_names;
                    index.walk_body(
                        &handler.node.body,
                        &mut HashMap::new(),
                        &mut names,
                        &mut reported,
                        !dynamic,
                        file,
                        &mut diagnostics,
                    );
                    all_handler_names.extend(names);
                }
                index.decl_exprs(d, file, &mut diagnostics);
                if let Some(stuck) = &d.stuck_policy {
                    index.run_body(
                        &stuck.node.body,
                        all_handler_names,
                        true,
                        file,
                        &mut diagnostics,
                    );
                }
            }
            TopLevel::Endpoint(d) => {
                let mut initial = param_names(&d.params);
                initial.insert("request".to_string());
                index.run_body(&d.body, initial, true, file, &mut diagnostics);
            }
            TopLevel::FnMain(d) => {
                index.run_body(&d.body, HashSet::new(), true, file, &mut diagnostics);
            }
            TopLevel::Import(d) => {
                index.run_expr_no_names(&d.source, file, &mut diagnostics);
            }
            TopLevel::States(d) => {
                for t in &d.transitions {
                    if let Some(cond) = &t.node.condition {
                        // Transition guards are not evaluated by the runtime
                        // yet (`StateMachine::new` drops them), so there is no
                        // Env to resolve names against.
                        index.run_expr_no_names(cond, file, &mut diagnostics);
                    }
                }
            }
            TopLevel::System(d) => {
                let mut initial = HashSet::new();
                for binding in &d.bindings {
                    initial.insert(binding.node.alias.clone());
                    initial.insert(binding.node.target.clone());
                }
                let mut reported = HashSet::new();
                for wire in &d.wiring {
                    index.run_expr_with(
                        wire,
                        &initial,
                        &mut reported,
                        true,
                        file,
                        &mut diagnostics,
                    );
                }
            }
            // No expression or type slots to walk; `removed_types` already
            // covered the declaration type names.
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::Contract(_)
            | TopLevel::Event(_)
            | TopLevel::TypeDef(_) => {}
        }
    }
    diagnostics
}

impl Index {
    /// Declaration-level expressions that no statement body owns: knowledge
    /// store paths and project ids, schedule prompts and subscribe filters. A
    /// `{!expr}` in any of them would otherwise slip past E163 — and a schedule
    /// prompt would be dropped silently by `extract_prompt_text` at wake time.
    fn decl_exprs(&self, agent: &AgentDecl, file: &str, diagnostics: &mut Vec<Diagnostic>) {
        if let Some(knowledge) = &agent.knowledge {
            // These slots are read as text only by `resolve_store_config`; no
            // Env exists for their interpolations.
            self.run_expr_no_names(&knowledge.node.store_path, file, diagnostics);
            if let Some(project_id) = &knowledge.node.project_id {
                self.run_expr_no_names(project_id, file, diagnostics);
            }
        }
        for schedule in &agent.schedules {
            if let Some(prompt) = &schedule.node.prompt {
                self.run_expr_no_names(prompt, file, diagnostics);
            }
        }
        for subscription in &agent.subscriptions {
            if let Some(filter) = &subscription.node.filter {
                let mut names = HashSet::from(["memory".to_string()]);
                self.add_event_bindings(&subscription.node.event_name.node, &mut names);
                let event = &subscription.node.event_name.node;
                let dynamic =
                    self.dynamic_events.contains(event) || !self.event_fields.contains_key(event);
                let mut reported = HashSet::new();
                self.run_expr_with(filter, &names, &mut reported, !dynamic, file, diagnostics);
            }
        }
    }

    fn add_event_bindings(&self, event: &str, names: &mut HashSet<String>) {
        names.insert("event".to_string());
        if let Some(fields) = self.event_fields.get(event) {
            names.extend(fields.iter().cloned());
        }
        if let Some(schema) = reserved_event_fields(event) {
            for (field, _) in schema {
                names.insert((*field).to_string());
            }
        }
        if let Some(count) = self.event_arg_counts.get(event) {
            for i in 0..*count {
                names.insert(format!("arg{i}"));
            }
        }
    }

    fn run_body(
        &self,
        stmts: &[Spanned<Stmt>],
        mut names: HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> HashSet<String> {
        let mut bindings = HashMap::new();
        let mut reported = HashSet::new();
        self.stmts_with(
            stmts,
            &mut bindings,
            &mut names,
            &mut reported,
            check_names,
            file,
            diagnostics,
        );
        names
    }

    fn run_expr(
        &self,
        expr: &Spanned<Expr>,
        names: HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let mut reported = HashSet::new();
        self.run_expr_with(expr, &names, &mut reported, check_names, file, diagnostics);
    }

    fn run_expr_with(
        &self,
        expr: &Spanned<Expr>,
        names: &HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        self.expr_with(expr, names, reported, check_names, file, diagnostics);
    }

    fn run_expr_no_names(
        &self,
        expr: &Spanned<Expr>,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let names = HashSet::new();
        let mut reported = HashSet::new();
        self.run_expr_with(expr, &names, &mut reported, false, file, diagnostics);
    }

    fn walk_body(
        &self,
        stmts: &[Spanned<Stmt>],
        bindings: &mut HashMap<String, Values>,
        names: &mut HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        self.stmts_with(
            stmts,
            bindings,
            names,
            reported,
            check_names,
            file,
            diagnostics,
        );
    }

    fn stmts_with(
        &self,
        stmts: &[Spanned<Stmt>],
        bindings: &mut HashMap<String, Values>,
        names: &mut HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        for stmt in stmts {
            self.stmt(
                stmt,
                bindings,
                names,
                reported,
                check_names,
                file,
                diagnostics,
            );
        }
    }

    /// Walk every expression a statement owns. The match is exhaustive on
    /// purpose: a new statement kind with an expression field cannot be added
    /// without a compile error here, so no template can hide in a discarded
    /// field (`{!expr}` in one would slip past E163).
    fn stmt(
        &self,
        stmt: &Spanned<Stmt>,
        bindings: &mut HashMap<String, Values>,
        names: &mut HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        match &stmt.node {
            Stmt::Bind(name, expr) => {
                self.expr_with(expr, names, reported, check_names, file, diagnostics);
                match bind_value(expr, self) {
                    Some(values) => bindings.insert(name.node.clone(), values),
                    None => bindings.remove(&name.node),
                };
                names.insert(name.node.clone());
            }
            Stmt::Give(e, metas) => {
                self.expr_with(e, names, reported, check_names, file, diagnostics);
                // `give x with key: value` — metadata values are ordinary
                // expressions, so `{!y}` there must be rejected as well.
                for meta in metas {
                    self.expr_with(
                        &meta.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Stmt::Say(e) | Stmt::ExprStmt(e) => {
                self.expr_with(e, names, reported, check_names, file, diagnostics);
            }
            Stmt::MemoryUpdate(_, index, value) => {
                if let Some(i) = index {
                    self.expr_with(i, names, reported, check_names, file, diagnostics);
                }
                self.expr_with(value, names, reported, check_names, file, diagnostics);
            }
            Stmt::Emit(name, args) => {
                if let Some(diag) =
                    crate::checker::emit_checker::reserved_event_diagnostic(name, file)
                {
                    diagnostics.push(diag);
                }
                for arg in args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Stmt::Forward(src, dst) => {
                self.expr_with(src, names, reported, check_names, file, diagnostics);
                // A bare destination is a target name, not a value read.
                let dst_check_names = check_names && !matches!(&dst.node, Expr::Ident(_));
                self.expr_with(dst, names, reported, dst_check_names, file, diagnostics);
            }
            Stmt::Learn(source, category) => {
                self.learn(source, names, reported, check_names, file, diagnostics);
                if let Some(c) = category {
                    self.expr_with(c, names, reported, check_names, file, diagnostics);
                }
            }
            Stmt::Match(m) => {
                self.expr_with(&m.subject, names, reported, check_names, file, diagnostics);
                let values = scrutinee_values(&m.subject, bindings);
                let mut after = names.clone();
                for arm in &m.arms {
                    self.pattern(
                        &arm.node.pattern,
                        values.as_ref(),
                        &m.subject,
                        file,
                        diagnostics,
                    );
                    let mut inner_values = bindings.clone();
                    let mut inner_names = names.clone();
                    collect_pattern_bindings(&arm.node.pattern, &mut inner_names);
                    self.stmt(
                        &arm.node.body,
                        &mut inner_values,
                        &mut inner_names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    after.extend(inner_names);
                }
                *names = after;
            }
            Stmt::IfElse(ie) => {
                self.expr_with(
                    &ie.condition,
                    names,
                    reported,
                    check_names,
                    file,
                    diagnostics,
                );
                let mut after = names.clone();
                let mut then_b = bindings.clone();
                let mut then_names = names.clone();
                self.stmts_with(
                    &ie.then_body,
                    &mut then_b,
                    &mut then_names,
                    reported,
                    check_names,
                    file,
                    diagnostics,
                );
                after.extend(then_names);
                for (cond, body) in &ie.else_ifs {
                    self.expr_with(cond, names, reported, check_names, file, diagnostics);
                    let mut b = bindings.clone();
                    let mut branch_names = names.clone();
                    self.stmts_with(
                        body,
                        &mut b,
                        &mut branch_names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    after.extend(branch_names);
                }
                if let Some(body) = &ie.else_body {
                    let mut b = bindings.clone();
                    let mut branch_names = names.clone();
                    self.stmts_with(
                        body,
                        &mut b,
                        &mut branch_names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    after.extend(branch_names);
                }
                *names = after;
            }
            Stmt::For(f) => {
                self.expr_with(&f.iterable, names, reported, check_names, file, diagnostics);
                let mut body_b = bindings.clone();
                body_b.remove(&f.binding.node);
                let mut body_names = names.clone();
                body_names.insert(f.binding.node.clone());
                // The body runs for each item; a binding anywhere in the body
                // can be present from an earlier iteration.
                collect_bound_names_in_stmts(&f.body, &mut body_names);
                self.stmts_with(
                    &f.body,
                    &mut body_b,
                    &mut body_names,
                    reported,
                    check_names,
                    file,
                    diagnostics,
                );
                names.extend(body_names);
            }
            Stmt::When(w) => {
                let mut after = names.clone();
                for clause in &w.clauses {
                    let subject = &clause.node.predicate.node.subject;
                    self.check_name_read(
                        &subject.node,
                        subject.span,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    let mut body_b = bindings.clone();
                    let mut body_names = names.clone();
                    self.stmt(
                        &clause.node.body,
                        &mut body_b,
                        &mut body_names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    after.extend(body_names);
                }
                if let Some(else_clause) = &w.else_body {
                    let mut body_b = bindings.clone();
                    let mut body_names = names.clone();
                    self.stmt(
                        &else_clause.node.body,
                        &mut body_b,
                        &mut body_names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                    after.extend(body_names);
                }
                *names = after;
            }
            Stmt::StartTimer { context, .. } | Stmt::CancelTimer { context, .. } => {
                if let Some(c) = context {
                    self.expr_with(c, names, reported, check_names, file, diagnostics);
                }
            }
            Stmt::Retire(r) => {
                if let Some(target) = &r.target {
                    self.expr_with(target, names, reported, check_names, file, diagnostics);
                }
                if let Some(path) = &r.knowledge_export {
                    self.expr_with(path, names, reported, check_names, file, diagnostics);
                }
            }
            Stmt::Spawn(s) => {
                if let Some(alias) = &s.alias {
                    self.expr_with(alias, names, reported, check_names, file, diagnostics);
                }
                for option in &s.options {
                    if let Some(e) = spawn_option_expr(&option.node) {
                        self.expr_with(e, names, reported, check_names, file, diagnostics);
                    }
                }
                if let Some(binding) = &s.binding {
                    bindings.remove(&binding.node);
                    names.insert(binding.node.clone());
                }
            }
            // Plain names with no expression slot: `escalate to x`,
            // `transition to x`, `reset x`.
            Stmt::Escalate(_) | Stmt::TransitionTo(_) | Stmt::ResetTimer(_) => {}
        }
    }

    fn learn(
        &self,
        source: &Spanned<LearnSource>,
        names: &HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        match &source.node {
            LearnSource::Direct(e) | LearnSource::FromDocument(e) => {
                self.expr_with(e, names, reported, check_names, file, diagnostics)
            }
            LearnSource::FromInteraction(args) => {
                for arg in args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
        }
    }

    fn check_name_read(
        &self,
        name: &str,
        span: Span,
        names: &HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        if !check_names || names.contains(name) || name.starts_with(|c: char| c.is_uppercase()) {
            return;
        }
        if !reported.insert(name.to_string()) {
            return;
        }
        diagnostics.push(undefined_name(name, span, names, self, file));
    }

    /// E160 — a plain call whose target resolves to nothing, and E168 — a
    /// plain name read before any path in the same body can bind it.
    fn expr_with(
        &self,
        expr: &Spanned<Expr>,
        names: &HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        if let Expr::Call(call) = &expr.node {
            if !self.is_callable(&call.name.node) {
                diagnostics.push(undefined_call(&call.name, self, file));
            }
        }
        self.walk_expr(expr, names, reported, check_names, file, diagnostics);
    }

    fn walk_expr(
        &self,
        expr: &Spanned<Expr>,
        names: &HashSet<String>,
        reported: &mut HashSet<String>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        match &expr.node {
            Expr::NumberLit(_) | Expr::BoolLit(_) => {}
            Expr::Ident(name) => {
                self.check_name_read(
                    name,
                    expr.span,
                    names,
                    reported,
                    check_names,
                    file,
                    diagnostics,
                );
            }
            Expr::TypeAccess(type_name, _) => push_removed_type(type_name, file, diagnostics),
            Expr::Template(parts) => {
                for part in parts {
                    match &part.node {
                        TemplatePart::Interp(e) => {
                            self.expr_with(e, names, reported, check_names, file, diagnostics);
                        }
                        TemplatePart::RawInterp(e) => {
                            diagnostics.push(raw_interp_removed(&part.span, file));
                            // Keep walking so nested E160/E163 surfaces, but
                            // raw interpolation is already rejected as a whole.
                            self.expr_with(e, names, reported, false, file, diagnostics);
                        }
                        TemplatePart::Text(_) => {}
                    }
                }
            }
            Expr::Call(c) => {
                for arg in &c.args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Expr::Constructor(c) => {
                push_removed_type(&c.type_name, file, diagnostics);
                for arg in &c.args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Expr::Reason(r) => {
                self.expr_with(&r.prompt, names, reported, check_names, file, diagnostics);
            }
            Expr::Classify(c) => {
                self.expr_with(&c.input, names, reported, check_names, file, diagnostics);
            }
            Expr::Search(e)
            | Expr::Recall(e)
            | Expr::Exec(e)
            | Expr::Paren(e)
            | Expr::GlobAccess(e) => {
                self.expr_with(e, names, reported, check_names, file, diagnostics);
            }
            Expr::Command(c) => {
                self.expr_with(&c.cmd, names, reported, check_names, file, diagnostics);
                if let Some(dir) = &c.working_dir {
                    self.expr_with(dir, names, reported, check_names, file, diagnostics);
                }
                if let Some(env) = &c.env {
                    for entry in env {
                        self.expr_with(
                            &entry.node.value,
                            names,
                            reported,
                            check_names,
                            file,
                            diagnostics,
                        );
                    }
                }
            }
            Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
                for arg in args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Expr::TryOr(a, b) | Expr::BinOp(a, _, b) | Expr::Index(a, b) => {
                self.expr_with(a, names, reported, check_names, file, diagnostics);
                self.expr_with(b, names, reported, check_names, file, diagnostics);
            }
            Expr::UnaryOp(_, e) => {
                self.expr_with(e, names, reported, check_names, file, diagnostics);
            }
            Expr::FieldAccess(e, _) => {
                if !matches!(&e.node, Expr::Ident(name) if name == "skill") {
                    self.expr_with(e, names, reported, check_names, file, diagnostics);
                }
            }
            Expr::Compose(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i == 0 {
                        self.expr_with(item, names, reported, check_names, file, diagnostics);
                    } else {
                        let mut pipe_names = names.clone();
                        pipe_names.insert("_pipe".to_string());
                        self.expr_with(item, &pipe_names, reported, check_names, file, diagnostics);
                    }
                }
            }
            Expr::FanOut(items) | Expr::ArrayLit(items) => {
                for item in items {
                    self.expr_with(item, names, reported, check_names, file, diagnostics);
                }
            }
            Expr::MethodCall(inner, _, args) => {
                if expr.node.knowledge_query_args().is_some() {
                    check_knowledge_query_args(expr, args, file, diagnostics);
                }
                let exempt_receiver = match &inner.node {
                    Expr::Ident(ns) => is_runtime_namespace(ns) || self.pools.contains(ns),
                    Expr::FieldAccess(target, _) => {
                        matches!(&target.node, Expr::Ident(prefix) if prefix == "skill")
                    }
                    _ => false,
                };
                if !exempt_receiver {
                    self.expr_with(inner, names, reported, check_names, file, diagnostics);
                }
                for arg in args {
                    self.expr_with(
                        &arg.node.value,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Expr::Session(s) => {
                self.expr_with(&s.name, names, reported, check_names, file, diagnostics);
                for e in [&s.agent, &s.prompt, &s.tools, &s.budget]
                    .into_iter()
                    .flatten()
                {
                    self.expr_with(e, names, reported, check_names, file, diagnostics);
                }
                let mut hook_names = names.clone();
                hook_names.insert("it".to_string());
                for hook in [&s.on_progress, &s.on_complete].into_iter().flatten() {
                    if let Some(diag) = crate::checker::emit_checker::reserved_event_diagnostic(
                        &hook.node.event,
                        file,
                    ) {
                        diagnostics.push(diag);
                    }
                    for arg in &hook.node.args {
                        self.expr_with(
                            &arg.node.value,
                            &hook_names,
                            reported,
                            check_names,
                            file,
                            diagnostics,
                        );
                    }
                }
                if let Some(isolate) = &s.isolate {
                    self.expr_with(
                        &isolate.branch,
                        names,
                        reported,
                        check_names,
                        file,
                        diagnostics,
                    );
                }
            }
            Expr::Find(f) => {
                // `find "spec_{topic}"` — the alias is a template, so any call
                // inside its interpolations still has to resolve.
                if let FindKind::ByAlias(alias) = &f.kind {
                    self.expr_with(alias, names, reported, check_names, file, diagnostics);
                }
            }
        }
    }

    /// E161/E162 — a constructor pattern checked against a known value set.
    fn pattern(
        &self,
        pattern: &Spanned<Pattern>,
        values: Option<&Values>,
        subject: &Spanned<Expr>,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let (Some(values), Pattern::Constructor(name, _)) = (values, &pattern.node) else {
            return;
        };
        match values {
            Values::Literals(literals) => {
                if literals.iter().any(|l| l == name) {
                    return;
                }
                if let Some(exact) = literals.iter().find(|l| l.eq_ignore_ascii_case(name)) {
                    diagnostics.push(case_mismatch(name, exact, pattern, file));
                } else if !self.types.contains(name) {
                    diagnostics.push(impossible_pattern(name, subject, values, pattern, file));
                }
            }
            Values::Record(type_name) => {
                if type_name != name && !self.types.contains(name) {
                    diagnostics.push(impossible_pattern(name, subject, values, pattern, file));
                }
            }
        }
    }
}

fn param_names(params: &[Spanned<Param>]) -> HashSet<String> {
    params.iter().map(|param| param.node.name.clone()).collect()
}

fn is_runtime_namespace(name: &str) -> bool {
    RUNTIME_NAMESPACES.contains(&name)
}

fn collect_pattern_bindings(pattern: &Spanned<Pattern>, names: &mut HashSet<String>) {
    match &pattern.node {
        Pattern::Wildcard => {}
        Pattern::Binding(name) => {
            names.insert(name.clone());
        }
        Pattern::Constructor(_, patterns) => {
            for pattern in patterns {
                collect_pattern_bindings(pattern, names);
            }
        }
    }
}

fn collect_bound_names_in_stmts(stmts: &[Spanned<Stmt>], names: &mut HashSet<String>) {
    for stmt in stmts {
        collect_bound_names_in_stmt(stmt, names);
    }
}

fn collect_bound_names_in_stmt(stmt: &Spanned<Stmt>, names: &mut HashSet<String>) {
    match &stmt.node {
        Stmt::Bind(name, _) => {
            names.insert(name.node.clone());
        }
        Stmt::IfElse(ie) => {
            collect_bound_names_in_stmts(&ie.then_body, names);
            for (_, body) in &ie.else_ifs {
                collect_bound_names_in_stmts(body, names);
            }
            if let Some(body) = &ie.else_body {
                collect_bound_names_in_stmts(body, names);
            }
        }
        Stmt::Match(m) => {
            for arm in &m.arms {
                collect_pattern_bindings(&arm.node.pattern, names);
                collect_bound_names_in_stmt(&arm.node.body, names);
            }
        }
        Stmt::For(f) => {
            names.insert(f.binding.node.clone());
            collect_bound_names_in_stmts(&f.body, names);
        }
        Stmt::When(w) => {
            for clause in &w.clauses {
                collect_bound_names_in_stmt(&clause.node.body, names);
            }
            if let Some(else_clause) = &w.else_body {
                collect_bound_names_in_stmt(&else_clause.node.body, names);
            }
        }
        Stmt::Spawn(s) => {
            if let Some(binding) = &s.binding {
                names.insert(binding.node.clone());
            }
        }
        _ => {}
    }
}

fn record_event_emit(index: &mut Index, event: &str, args: &[Spanned<CallArg>]) {
    let mut labels = Vec::new();
    let mut positional = 0usize;
    for arg in args {
        match &arg.node.label {
            Some(label) => labels.push(label.node.clone()),
            None => positional += 1,
        }
    }
    let fields = index.event_fields.entry(event.to_string()).or_default();
    fields.extend(labels);
    let count = index.event_arg_counts.entry(event.to_string()).or_insert(0);
    *count = (*count).max(positional);
}

fn scan_program(program: &Program, index: &mut Index) {
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                for param in &d.needs {
                    index.candidates.insert(param.node.name.clone());
                }
                match &d.body.node {
                    TaskBody::Do(stmts) => scan_stmts(stmts, index),
                    TaskBody::Is(expr) => scan_expr(expr, index),
                }
                if let Some(stmts) = &d.if_fails {
                    scan_stmts(stmts, index);
                }
            }
            TopLevel::Pure(d) => {
                for param in &d.needs {
                    index.candidates.insert(param.node.name.clone());
                }
                scan_stmts(&d.body, index);
            }
            TopLevel::Flow(d) => {
                for param in &d.needs {
                    index.candidates.insert(param.node.name.clone());
                }
                for stage in &d.stages {
                    for needs in &stage.node.needs {
                        index.candidates.insert(needs.node.stage.clone());
                    }
                    scan_stmts(&stage.node.body, index);
                }
            }
            TopLevel::Agent(d) => {
                for field in &d.memory {
                    index.candidates.insert(field.node.name.clone());
                }
                if let Some(knowledge) = &d.knowledge {
                    scan_expr(&knowledge.node.store_path, index);
                    if let Some(project_id) = &knowledge.node.project_id {
                        scan_expr(project_id, index);
                    }
                }
                for handler in &d.handlers {
                    for param in &handler.node.params {
                        index.candidates.insert(param.node.name.clone());
                    }
                    for requires in &handler.node.requires {
                        scan_expr(&requires.node.condition, index);
                        if let Some(on_fail) = &requires.node.on_fail {
                            if let FailPolicy::Give(expr) = &on_fail.node {
                                scan_expr(expr, index);
                            }
                        }
                    }
                    scan_stmts(&handler.node.body, index);
                }
                for subscription in &d.subscriptions {
                    if let Some(filter) = &subscription.node.filter {
                        scan_expr(filter, index);
                    }
                }
                for schedule in &d.schedules {
                    if let Some(prompt) = &schedule.node.prompt {
                        scan_expr(prompt, index);
                    }
                }
                if let Some(stuck) = &d.stuck_policy {
                    scan_stmts(&stuck.node.body, index);
                }
            }
            TopLevel::Endpoint(d) => {
                for param in &d.params {
                    index.candidates.insert(param.node.name.clone());
                }
                scan_stmts(&d.body, index);
            }
            TopLevel::FnMain(d) => scan_stmts(&d.body, index),
            TopLevel::States(d) => {
                for transition in &d.transitions {
                    if let Some(condition) = &transition.node.condition {
                        scan_expr(condition, index);
                    }
                }
            }
            TopLevel::System(d) => {
                for wire in &d.wiring {
                    scan_expr(wire, index);
                }
            }
            TopLevel::Import(d) => scan_expr(&d.source, index),
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::Contract(_)
            | TopLevel::Event(_)
            | TopLevel::TypeDef(_) => {}
        }
    }
}

fn scan_stmts(stmts: &[Spanned<Stmt>], index: &mut Index) {
    for stmt in stmts {
        scan_stmt(stmt, index);
    }
}

fn scan_stmt(stmt: &Spanned<Stmt>, index: &mut Index) {
    match &stmt.node {
        Stmt::Bind(name, expr) => {
            index.candidates.insert(name.node.clone());
            scan_expr(expr, index);
        }
        Stmt::Give(expr, metas) => {
            scan_expr(expr, index);
            for meta in metas {
                scan_expr(&meta.node.value, index);
            }
        }
        Stmt::Say(expr) | Stmt::ExprStmt(expr) => scan_expr(expr, index),
        Stmt::MemoryUpdate(_, idx, value) => {
            if let Some(i) = idx {
                scan_expr(i, index);
            }
            scan_expr(value, index);
        }
        Stmt::Emit(name, args) => {
            record_event_emit(index, &name.node, args);
            for arg in args {
                scan_expr(&arg.node.value, index);
            }
        }
        Stmt::Forward(src, dst) => {
            scan_expr(src, index);
            scan_expr(dst, index);
        }
        Stmt::Learn(source, category) => {
            match &source.node {
                LearnSource::Direct(e) | LearnSource::FromDocument(e) => scan_expr(e, index),
                LearnSource::FromInteraction(args) => {
                    for arg in args {
                        scan_expr(&arg.node.value, index);
                    }
                }
            }
            if let Some(category) = category {
                scan_expr(category, index);
            }
        }
        Stmt::Match(m) => {
            scan_expr(&m.subject, index);
            for arm in &m.arms {
                scan_pattern(&arm.node.pattern, index);
                scan_stmt(&arm.node.body, index);
            }
        }
        Stmt::IfElse(ie) => {
            scan_expr(&ie.condition, index);
            scan_stmts(&ie.then_body, index);
            for (cond, body) in &ie.else_ifs {
                scan_expr(cond, index);
                scan_stmts(body, index);
            }
            if let Some(body) = &ie.else_body {
                scan_stmts(body, index);
            }
        }
        Stmt::For(f) => {
            scan_expr(&f.iterable, index);
            index.candidates.insert(f.binding.node.clone());
            scan_stmts(&f.body, index);
        }
        Stmt::When(w) => {
            for clause in &w.clauses {
                index
                    .candidates
                    .insert(clause.node.predicate.node.subject.node.clone());
                scan_stmt(&clause.node.body, index);
            }
            if let Some(else_clause) = &w.else_body {
                scan_stmt(&else_clause.node.body, index);
            }
        }
        Stmt::StartTimer { context, .. } | Stmt::CancelTimer { context, .. } => {
            if let Some(context) = context {
                scan_expr(context, index);
            }
        }
        Stmt::Retire(r) => {
            if let Some(target) = &r.target {
                scan_expr(target, index);
            }
            if let Some(path) = &r.knowledge_export {
                scan_expr(path, index);
            }
        }
        Stmt::Spawn(s) => {
            if let Some(binding) = &s.binding {
                index.candidates.insert(binding.node.clone());
            }
            if let Some(alias) = &s.alias {
                scan_expr(alias, index);
            }
            for option in &s.options {
                if let Some(e) = spawn_option_expr(&option.node) {
                    scan_expr(e, index);
                }
            }
        }
        Stmt::Escalate(_) | Stmt::TransitionTo(_) | Stmt::ResetTimer(_) => {}
    }
}

fn scan_pattern(pattern: &Spanned<Pattern>, index: &mut Index) {
    match &pattern.node {
        Pattern::Wildcard => {}
        Pattern::Binding(name) => {
            index.candidates.insert(name.clone());
        }
        Pattern::Constructor(_, patterns) => {
            for pattern in patterns {
                scan_pattern(pattern, index);
            }
        }
    }
}

fn scan_expr(expr: &Spanned<Expr>, index: &mut Index) {
    match &expr.node {
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::Ident(_) | Expr::TypeAccess(_, _) => {}
        Expr::Template(parts) => {
            for part in parts {
                match &part.node {
                    TemplatePart::Interp(e) | TemplatePart::RawInterp(e) => scan_expr(e, index),
                    TemplatePart::Text(_) => {}
                }
            }
        }
        Expr::Call(c) => {
            for arg in &c.args {
                scan_expr(&arg.node.value, index);
            }
        }
        Expr::Constructor(c) => {
            for arg in &c.args {
                scan_expr(&arg.node.value, index);
            }
        }
        Expr::Reason(r) => scan_expr(&r.prompt, index),
        Expr::Classify(c) => scan_expr(&c.input, index),
        Expr::Search(e)
        | Expr::Recall(e)
        | Expr::Exec(e)
        | Expr::Paren(e)
        | Expr::GlobAccess(e) => scan_expr(e, index),
        Expr::Command(c) => {
            scan_expr(&c.cmd, index);
            if let Some(dir) = &c.working_dir {
                scan_expr(dir, index);
            }
            if let Some(env) = &c.env {
                for entry in env {
                    scan_expr(&entry.node.value, index);
                }
            }
        }
        Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
            for arg in args {
                scan_expr(&arg.node.value, index);
            }
        }
        Expr::TryOr(a, b) | Expr::BinOp(a, _, b) | Expr::Index(a, b) => {
            scan_expr(a, index);
            scan_expr(b, index);
        }
        Expr::UnaryOp(_, e) | Expr::FieldAccess(e, _) => scan_expr(e, index),
        Expr::Compose(items) | Expr::FanOut(items) | Expr::ArrayLit(items) => {
            for item in items {
                scan_expr(item, index);
            }
        }
        Expr::MethodCall(inner, _, args) => {
            scan_expr(inner, index);
            for arg in args {
                scan_expr(&arg.node.value, index);
            }
        }
        Expr::Session(s) => {
            scan_expr(&s.name, index);
            for e in [&s.agent, &s.prompt, &s.tools, &s.budget]
                .into_iter()
                .flatten()
            {
                scan_expr(e, index);
            }
            for hook in [&s.on_progress, &s.on_complete].into_iter().flatten() {
                record_event_emit(index, &hook.node.event.node, &hook.node.args);
                for arg in &hook.node.args {
                    scan_expr(&arg.node.value, index);
                }
            }
            if let Some(isolate) = &s.isolate {
                scan_expr(&isolate.branch, index);
            }
        }
        Expr::Find(f) => {
            if let FindKind::ByAlias(alias) = &f.kind {
                scan_expr(alias, index);
            }
        }
    }
}

/// E014 — validate `knowledge.query(query:, max_tokens:)` argument names and
/// every value whose type is visible in the AST. Dynamic values are left to
/// the runtime.
fn check_knowledge_query_args(
    expr: &Spanned<Expr>,
    args: &[Spanned<CallArg>],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let parsed = match parse_knowledge_query_args(args, expr.span) {
        Ok(parsed) => parsed,
        Err(errors) => {
            for err in errors {
                diagnostics.push(Diagnostic::error(
                    "E014",
                    file,
                    err.message,
                    err.span.start..err.span.end,
                    "invalid knowledge.query argument",
                ));
            }
            return;
        }
    };

    let query_span = parsed.query.node.value.span;
    if let Some(kind) = static_type(&parsed.query.node.value) {
        if kind != "Text" {
            diagnostics.push(Diagnostic::error(
                "E014",
                file,
                format!("knowledge.query: argument `query` must be Text, got {kind}"),
                query_span.start..query_span.end,
                "knowledge.query requires a Text query",
            ));
        }
    }

    let tokens_expr = &parsed.max_tokens.node.value;
    let tokens_span = tokens_expr.span;
    if let Some(n) = static_number_literal(tokens_expr) {
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
            diagnostics.push(Diagnostic::error(
                "E014",
                file,
                format!("knowledge.query: argument `max_tokens` must be a non-negative integer, got {n}"),
                tokens_span.start..tokens_span.end,
                "max_tokens is a whole-number token estimate",
            ));
        }
    } else if let Some(kind) = static_type(tokens_expr) {
        if kind != "Number" {
            diagnostics.push(Diagnostic::error(
                "E014",
                file,
                format!("knowledge.query: argument `max_tokens` must be a Number, got {kind}"),
                tokens_span.start..tokens_span.end,
                "max_tokens takes a non-negative integer",
            ));
        }
    }
}

fn static_type(expr: &Spanned<Expr>) -> Option<&'static str> {
    match &expr.node {
        Expr::Paren(inner) => static_type(inner),
        Expr::Template(_) => Some("Text"),
        Expr::NumberLit(_) => Some("Number"),
        Expr::BoolLit(_) => Some("Bool"),
        Expr::ArrayLit(_) => Some("Array"),
        Expr::UnaryOp(op, inner) => match op.node {
            UnaryOp::Not => Some("Bool"),
            UnaryOp::Neg => (static_type(inner) == Some("Number")).then_some("Number"),
        },
        Expr::BinOp(a, op, b) => match op.node {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => Some("Bool"),
            BinOp::And | BinOp::Or => Some("Bool"),
            BinOp::Add => match (static_type(a), static_type(b)) {
                (Some("Number"), Some("Number")) => Some("Number"),
                (Some("Text"), Some("Text")) => Some("Text"),
                (Some("Array"), Some("Array")) => Some("Array"),
                _ => None,
            },
            BinOp::Sub | BinOp::Mul | BinOp::Div => (static_type(a) == Some("Number")
                && static_type(b) == Some("Number"))
            .then_some("Number"),
        },
        _ => None,
    }
}

fn static_number_literal(expr: &Spanned<Expr>) -> Option<f64> {
    match &expr.node {
        Expr::Paren(inner) => static_number_literal(inner),
        Expr::NumberLit(n) => Some(*n),
        Expr::UnaryOp(op, inner) if op.node == UnaryOp::Neg => {
            static_number_literal(inner).map(|n| -n)
        }
        Expr::BinOp(a, op, b) => {
            let left = static_number_literal(a)?;
            let right = static_number_literal(b)?;
            match op.node {
                BinOp::Add => Some(left + right),
                BinOp::Sub => Some(left - right),
                BinOp::Mul => Some(left * right),
                BinOp::Div => Some(left / right),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A binding's statically known value set, if any.
fn bind_value(expr: &Spanned<Expr>, index: &Index) -> Option<Values> {
    match &expr.node {
        Expr::Classify(c) => Some(Values::Literals(
            c.labels.iter().map(|l| l.node.clone()).collect(),
        )),
        Expr::Call(c) if index.literal_gives.contains_key(&c.name.node) => {
            Some(Values::Literals(index.literal_gives[&c.name.node].clone()))
        }
        Expr::Call(c) if index.types.contains(&c.name.node) => {
            Some(Values::Record(c.name.node.clone()))
        }
        _ => None,
    }
}

/// The value set of a scrutinee — only identifiers bound in the same body.
fn scrutinee_values(expr: &Spanned<Expr>, bindings: &HashMap<String, Values>) -> Option<Values> {
    match &expr.node {
        Expr::Ident(name) => bindings.get(name).cloned(),
        _ => None,
    }
}

fn spawn_option_expr(option: &SpawnOption) -> Option<&Spanned<Expr>> {
    match option {
        SpawnOption::ConfidenceCap(e)
        | SpawnOption::MemoryInit(_, e)
        | SpawnOption::KnowledgeFilter(e) => Some(e),
        SpawnOption::Isolate(config) => Some(&config.branch),
    }
}

/// Literal `give` values of a task, or `None` if any `give` is not a Text
/// literal (in which case the task's value set is not statically known).
fn task_literal_gives(decl: &TaskDecl) -> Option<Vec<String>> {
    let mut out = match &decl.body.node {
        TaskBody::Do(stmts) => literal_gives_in(stmts)?,
        TaskBody::Is(_) => return None,
    };
    if let Some(if_fails) = &decl.if_fails {
        out.extend(literal_gives_in(if_fails)?);
    }
    (!out.is_empty()).then_some(out)
}

fn literal_gives_in(stmts: &[Spanned<Stmt>]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for stmt in stmts {
        out.extend(literal_gives_stmt(stmt)?);
    }
    Some(out)
}

fn literal_gives_stmt(stmt: &Spanned<Stmt>) -> Option<Vec<String>> {
    match &stmt.node {
        Stmt::Give(e, _) => literal_text(e).map(|text| vec![text]),
        Stmt::When(w) => {
            let mut out = Vec::new();
            for clause in &w.clauses {
                out.extend(literal_gives_stmt(&clause.node.body)?);
            }
            if let Some(else_clause) = &w.else_body {
                out.extend(literal_gives_stmt(&else_clause.node.body)?);
            }
            Some(out)
        }
        Stmt::IfElse(ie) => {
            let mut out = literal_gives_in(&ie.then_body)?;
            for (_, body) in &ie.else_ifs {
                out.extend(literal_gives_in(body)?);
            }
            if let Some(body) = &ie.else_body {
                out.extend(literal_gives_in(body)?);
            }
            Some(out)
        }
        Stmt::Match(m) => {
            let mut out = Vec::new();
            for arm in &m.arms {
                out.extend(literal_gives_stmt(&arm.node.body)?);
            }
            Some(out)
        }
        Stmt::For(f) => literal_gives_in(&f.body),
        _ => Some(Vec::new()),
    }
}

/// A template with no interpolation is a compile-time Text literal.
fn literal_text(expr: &Spanned<Expr>) -> Option<String> {
    let Expr::Template(parts) = &expr.node else {
        return None;
    };
    let mut text = String::new();
    for part in parts {
        match &part.node {
            TemplatePart::Text(t) => text.push_str(t),
            TemplatePart::Interp(_) | TemplatePart::RawInterp(_) => return None,
        }
    }
    Some(text)
}

// ── Removed surfaces (#485) ─────────────────────────────────────

/// E164 — the removed `Html` type in any declaration type slot. `Html` now
/// parses as a custom type name, so it has to be rejected by name.
fn removed_types(program: &Program, file: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                removed_params(&d.needs, file, &mut diagnostics);
                removed_output(&d.gives, file, &mut diagnostics);
            }
            TopLevel::Pure(d) => {
                removed_params(&d.needs, file, &mut diagnostics);
                removed_output(&d.gives, file, &mut diagnostics);
            }
            TopLevel::Endpoint(d) => {
                removed_params(&d.params, file, &mut diagnostics);
                removed_output(&d.return_type, file, &mut diagnostics);
            }
            TopLevel::Flow(d) => {
                removed_params(&d.needs, file, &mut diagnostics);
                removed_output(&d.gives, file, &mut diagnostics);
            }
            TopLevel::Event(d) => removed_fields(&d.fields, file, &mut diagnostics),
            TopLevel::TypeDef(d) => removed_fields(&d.fields, file, &mut diagnostics),
            TopLevel::Agent(d) => {
                removed_fields(&d.memory, file, &mut diagnostics);
                for handler in &d.handlers {
                    removed_params(&handler.node.params, file, &mut diagnostics);
                    if let Some(payload) = &handler.node.payload_type {
                        push_removed_type(payload, file, &mut diagnostics);
                    }
                }
            }
            TopLevel::Contract(d) => {
                for method in &d.methods {
                    removed_params(&method.node.params, file, &mut diagnostics);
                    push_removed_type(&method.node.return_type, file, &mut diagnostics);
                }
            }
            // No `TypeName` slots: `use` paths, pool worker names, warden
            // symbol names, system bindings, states transitions, `fn main`
            // and import layers are all plain strings.
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::System(_)
            | TopLevel::States(_)
            | TopLevel::FnMain(_)
            | TopLevel::Import(_) => {}
        }
    }
    diagnostics
}

fn removed_params(params: &[Spanned<Param>], file: &str, out: &mut Vec<Diagnostic>) {
    for param in params {
        push_removed_type(&param.node.type_name, file, out);
    }
}

fn removed_fields(fields: &[Spanned<FieldDef>], file: &str, out: &mut Vec<Diagnostic>) {
    for field in fields {
        push_removed_type(&field.node.type_name, file, out);
    }
}

fn removed_output(output: &Option<Spanned<OutputType>>, file: &str, out: &mut Vec<Diagnostic>) {
    if let Some(output) = output {
        for ty in &output.node.types {
            push_removed_type(ty, file, out);
        }
    }
}

fn push_removed_type(ty: &Spanned<TypeName>, file: &str, out: &mut Vec<Diagnostic>) {
    if let Some((name, help)) = removed_type_name(&ty.node) {
        out.push(
            Diagnostic::error(
                "E164",
                file,
                format!("unknown type `{name}`"),
                ty.span.start..ty.span.end,
                "this type is no longer part of the language",
            )
            .with_help(help),
        );
    }
}

fn removed_type_name(ty: &TypeName) -> Option<(&'static str, &'static str)> {
    match ty {
        TypeName::Custom(name) => REMOVED_TYPES.iter().copied().find(|(n, _)| n == name),
        TypeName::Array(inner, _) => removed_type_name(inner),
        _ => None,
    }
}

/// E163 — `{!expr}` stayed in the grammar so it cannot silently parse as the
/// negation `{ !expr }`, but it is no longer part of the language.
fn raw_interp_removed(span: &Span, file: &str) -> Diagnostic {
    Diagnostic::error(
        "E163",
        file,
        "`{!expr}` raw interpolation was removed in v0.3 with the Html type; use `{expr}` (see CHANGELOG, #485)",
        span.start..span.end,
        "raw interpolation only existed to skip the Html auto-escaping",
    )
}

// ── Diagnostics ─────────────────────────────────────────────────

/// How to check a call target that may live in a sibling source of the same
/// project: a bare `forge check` only sees the files it is handed.
const PROJECT_HINT: &str = "if it is declared in another file of this project, check the files together: `forge check --merge <files>` or `forge check --manifest forge.project.toml`";

fn undefined_call(name: &Spanned<String>, index: &Index, file: &str) -> Diagnostic {
    let target = &name.node;
    let closest = closest_name(target, index.callable.iter());
    // #485 — `asset()` left core with static file serving in v0.3; a stale
    // call site gets a pointer instead of a dead end.
    let mut help = if target == "asset" {
        "`asset()` was removed in v0.3 with static file serving (see CHANGELOG, #485)".to_string()
    } else {
        match &closest {
            Some(closest) => format!("did you mean `{closest}`?"),
            None => format!("declare a task or pure named `{target}`"),
        }
    };
    if target != "asset" && (index.composed || closest.is_none()) {
        help.push(' ');
        help.push_str(PROJECT_HINT);
    }
    Diagnostic::error(
        "E160",
        file,
        format!("call to undeclared function `{target}`"),
        name.span.start..name.span.end,
        "no task, pure, flow, pool or built-in matches this name",
    )
    .with_help(help)
}

fn undefined_name(
    name: &str,
    span: Span,
    names: &HashSet<String>,
    index: &Index,
    file: &str,
) -> Diagnostic {
    let closest = names
        .iter()
        .map(|candidate| (edit_distance(name, candidate), 0u8, candidate.as_str()))
        .chain(
            index
                .candidates
                .iter()
                .filter(|candidate| candidate.as_str() != name)
                .map(|candidate| (edit_distance(name, candidate), 1u8, candidate.as_str())),
        )
        .filter(|(distance, _, _)| *distance <= 2)
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)))
        .map(|(_, _, candidate)| candidate);
    let help = match closest {
        Some(closest) => format!("did you mean `{closest}`?"),
        None => format!("bind `{name}` before reading it"),
    };
    Diagnostic::error(
        "E168",
        file,
        format!("undeclared name `{name}`"),
        span.start..span.end,
        "no parameter, binding, loop variable or built-in matches this name",
    )
    .with_help(help)
}

fn impossible_pattern(
    name: &str,
    subject: &Spanned<Expr>,
    values: &Values,
    pattern: &Spanned<Pattern>,
    file: &str,
) -> Diagnostic {
    let described = describe(values);
    Diagnostic::error(
        "E161",
        file,
        format!(
            "pattern `{name}` never matches {} — it can only be {described}",
            subject_label(subject)
        ),
        pattern.span.start..pattern.span.end,
        "this arm is dead code and falls through",
    )
    .with_help(format!(
        "`{name}` is not a declared or built-in type; use one of {described}, or declare `type {name}`"
    ))
}

fn case_mismatch(name: &str, exact: &str, pattern: &Spanned<Pattern>, file: &str) -> Diagnostic {
    // A lowercase exact spelling cannot be written as a tag pattern (lowercase
    // patterns are bindings), so point at the label instead.
    let help = if exact.starts_with(|c: char| c.is_ascii_uppercase()) {
        format!("use the exact spelling `{exact}`")
    } else {
        format!("capitalise the `classify` label to `{name}` — a lowercase pattern is a binding, not a tag")
    };
    Diagnostic::error(
        "E162",
        file,
        format!("pattern `{name}` never matches `\"{exact}\"` — tag patterns compare exact text"),
        pattern.span.start..pattern.span.end,
        "this arm is dead code and falls through",
    )
    .with_help(help)
}

fn subject_label(subject: &Spanned<Expr>) -> String {
    match &subject.node {
        Expr::Ident(name) => format!("`{name}`"),
        _ => "the scrutinee".to_string(),
    }
}

fn describe(values: &Values) -> String {
    match values {
        Values::Literals(literals) => literals
            .iter()
            .map(|l| format!("\"{l}\""))
            .collect::<Vec<_>>()
            .join(", "),
        Values::Record(type_name) => format!("a `{type_name}` record"),
    }
}

/// Closest candidate within edit distance 2, if any. Ties break by name first
/// so the suggestion never depends on hash order, and a declared name beats a
/// builtin at the same distance.
fn closest_name<'a>(name: &str, declared: impl Iterator<Item = &'a String>) -> Option<&'a str> {
    declared
        .map(|c| (edit_distance(name, c), 0u8, c.as_str()))
        .chain(
            BUILTIN_CALLS
                .iter()
                .map(|b| (edit_distance(name, b), 1u8, *b)),
        )
        .filter(|(d, _, _)| *d <= 2)
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)))
        .map(|(_, _, name)| name)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = previous[j] + usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(substitute);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn diags(src: &str) -> Vec<Diagnostic> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
    }

    fn codes(src: &str) -> Vec<&'static str> {
        diags(src).iter().map(|d| d.code).collect()
    }

    // ── E160 — undeclared call targets ──────────────────────────

    #[test]
    fn resolution_flags_undeclared_call() {
        let ds = diags("fn main\n  say judge(\"x\")\n");
        assert_eq!(
            codes("fn main\n  say judge(\"x\")\n"),
            vec!["E160"],
            "{ds:?}"
        );
        assert!(ds[0].message.contains("judge"), "{:?}", ds[0].message);
        let expected = format!("declare a task or pure named `judge` {PROJECT_HINT}");
        assert_eq!(ds[0].help.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn resolution_asset_call_points_at_the_v0_3_removal() {
        // #485 — `asset()` left core with static file serving, so the help
        // points at the changelog instead of the closest declared name.
        let src = "fn main\n  say asset(\"logo.png\")\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert!(ds[0].message.contains("`asset`"), "{:?}", ds[0].message);
        assert_eq!(
            ds[0].help.as_deref(),
            Some("`asset()` was removed in v0.3 with static file serving (see CHANGELOG, #485)")
        );
    }

    #[test]
    fn resolution_help_points_at_merge_for_multi_file_projects() {
        // The dev-cycle workflow in ncmlabs/forge-clone-dev calls
        // `repo_config_for`, declared in a sibling manifest source:
        // `forge check <file>` alone cannot see it, so the help must say how
        // to check the files together.
        let src = "task t\n  gives Text\n  do\n    give repo_config_for(\"x\")\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        let help = ds[0].help.as_deref().expect("help");
        assert!(help.contains("--merge"), "{help}");
        // #495: the project-aware path names the flag that also registers skills.
        assert!(help.contains("--manifest forge.project.toml"), "{help}");
        assert!(
            help.starts_with("declare a task or pure named `repo_config_for`"),
            "{help}"
        );
    }

    #[test]
    fn resolution_help_points_at_merge_when_the_file_has_a_boundary_directive() {
        let src = "#! boundary: server\n\ntask greet\n  gives Text\n  do\n    give \"hi\"\n\nfn main\n  say greeet()\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        let help = ds[0].help.as_deref().expect("help");
        assert!(help.contains("did you mean `greet`?"), "{help}");
        assert!(help.contains("--merge"), "{help}");
    }

    #[test]
    fn resolution_suggests_the_closest_declared_name() {
        let src = "task greet\n  gives Text\n  do\n    give \"hi\"\n\nfn main\n  say greeet()\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `greet`?"));
    }

    #[test]
    fn resolution_allows_every_declared_callable_kind() {
        let src = r#"
task t
  gives Text
  do
    give "t"

pure p
  needs x: Text
  gives Text
  do
    give x

flow f
  stage s
    give p("x")

type Rec
  id: Text

fn main
  say t()
  say p("x")
  say f("x")
  say Rec("id")
  say winning_lines([1, 2, 3])
"#;
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_flags_calling_main() {
        // `fn main` is the entry point, not a call target: `Expr::Call` in the
        // executor never resolves it, so `main()` can only fail at runtime.
        // This test used to allow it (issue #496 review, item 2).
        let src = "fn main\n  say main()\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert!(ds[0].message.contains("`main`"), "{:?}", ds[0].message);
    }

    #[test]
    fn resolution_suggestion_breaks_ties_by_name_order() {
        // `ab` is one edit from both `aa` and `ac`: the alphabetically first
        // wins, so the help cannot depend on HashSet iteration order.
        let src = "task aa\n  gives Text\n  do\n    give \"a\"\n\ntask ac\n  gives Text\n  do\n    give \"c\"\n\nfn main\n  say ab()\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `aa`?"));
    }

    #[test]
    fn resolution_suggestion_prefers_a_declared_name_over_a_builtin() {
        // `winning_line` is one edit from the declared `winning_lane` and one
        // from the builtin `winning_lines`: the declaration wins.
        let src =
            "task winning_lane\n  gives Text\n  do\n    give \"a\"\n\nfn main\n  say winning_line()\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `winning_lane`?"));

        // Builtins still get suggested when nothing declared is closer.
        let src = "fn main\n  say winning_line([1, 2])\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `winning_lines`?"));
    }

    // ── E160 — walk coverage outside plain statements ───────────

    #[test]
    fn resolution_flags_calls_inside_session_sub_expressions() {
        let src = "fn main\n  s = session \"job\" tools deploy_tools() budget 10\n  say s\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert!(
            ds[0].message.contains("deploy_tools"),
            "{:?}",
            ds[0].message
        );
    }

    #[test]
    fn resolution_flags_calls_inside_find_interpolations() {
        let src = "fn main\n  existing = find \"spec_{agent_key(1)}\"\n  say existing\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E160"], "{ds:?}");
        assert!(ds[0].message.contains("agent_key"), "{:?}", ds[0].message);
    }

    #[test]
    fn resolution_flags_calls_inside_retire_target_and_export() {
        let target = "fn main\n  retire \"spec_{tag_for(1)}\"\n";
        let ds = diags(target);
        assert_eq!(codes(target), vec!["E160"], "{ds:?}");
        assert!(ds[0].message.contains("tag_for"), "{:?}", ds[0].message);

        let export = "task t\n  gives Text\n  do\n    retire \"worker\"\n      with knowledge export: \"{path_for(1)}\"\n    give \"done\"\n";
        let ds = diags(export);
        assert_eq!(codes(export), vec!["E160"], "{ds:?}");
        assert!(ds[0].message.contains("path_for"), "{:?}", ds[0].message);
    }

    // ── E161/E162 — impossible and case-mismatched patterns ─────

    const CLASSIFY_TASK: &str = "task t\n  needs pick: Text\n  gives Text\n  do\n";

    fn classify_task(arms: &str) -> String {
        format!(
            "{CLASSIFY_TASK}    result = classify pick into [\"Buy\"]\n    match result\n{arms}"
        )
    }

    #[test]
    fn resolution_flags_undeclared_variant_against_classify_labels() {
        let src =
            classify_task("      Nonexistent(who) -> give \"never\"\n      _ -> give \"other\"\n");
        let ds = diags(&src);
        assert_eq!(codes(&src), vec!["E161"], "{ds:?}");
        assert!(ds[0].message.contains("Nonexistent"), "{:?}", ds[0].message);
        assert!(ds[0].message.contains("\"Buy\""), "{:?}", ds[0].message);
    }

    #[test]
    fn resolution_allows_classify_label_exact_match() {
        let src = classify_task("      Buy(who) -> give \"buy\"\n      _ -> give \"other\"\n");
        assert_eq!(codes(&src), Vec::<&str>::new(), "{:?}", diags(&src));
    }

    #[test]
    fn resolution_flags_case_mismatched_tag() {
        let src = "task t\n  needs pick: Text\n  gives Text\n  do\n    result = classify pick into [\"positive\"]\n    match result\n      Positive -> give \"up\"\n      _ -> give \"other\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E162"], "{ds:?}");
        assert_eq!(
            ds[0].message,
            "pattern `Positive` never matches `\"positive\"` — tag patterns compare exact text"
        );
        assert_eq!(
            ds[0].help.as_deref(),
            Some(
                "capitalise the `classify` label to `Positive` — a lowercase pattern is a binding, not a tag"
            )
        );
    }

    #[test]
    fn resolution_flags_case_mismatched_uppercase_tag() {
        let src = classify_task("      BUY -> give \"buy\"\n      _ -> give \"other\"\n");
        let ds = diags(&src);
        assert_eq!(codes(&src), vec!["E162"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("use the exact spelling `Buy`"));
    }

    #[test]
    fn resolution_ignores_unknown_value_sets() {
        // `pick` is a parameter — nothing is known about it.
        let src = "task t\n  needs pick: Text\n  gives Text\n  do\n    match pick\n      Whatever -> give \"no\"\n      _ -> give \"other\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_ignores_declared_type_patterns_and_wildcards() {
        // A declared type is never flagged even when the value set is known,
        // and neither are `_` or binding patterns.
        let src = "type Order\n  id: Text\n\ntask t\n  needs pick: Text\n  gives Text\n  do\n    result = classify pick into [\"Buy\"]\n    match result\n      Order -> give \"order\"\n      _ -> give \"other\"\n      anything -> give \"{anything}\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_uses_literal_gives_as_the_value_set() {
        let src = "pure verdict\n  gives Text\n  do\n    give \"yes\"\n\ntask t\n  gives Text\n  do\n    v = verdict()\n    match v\n      Nope -> give \"a\"\n      _ -> give \"b\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E161"], "{ds:?}");
        assert!(ds[0].message.contains("\"yes\""), "{:?}", ds[0].message);
    }

    #[test]
    fn resolution_ignores_non_literal_gives() {
        let src = "pure verdict\n  needs x: Text\n  gives Text\n  do\n    give x\n\ntask t\n  needs x: Text\n  gives Text\n  do\n    v = verdict(x)\n    match v\n      Nope -> give \"a\"\n      _ -> give \"b\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_uses_declared_type_constructors_as_the_value_set() {
        let src = "type Order\n  id: Text\n\ntask t\n  gives Text\n  do\n    o = Order(\"a\")\n    match o\n      Other -> give \"a\"\n      Order -> give \"b\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E161"], "{ds:?}");
        assert!(
            ds[0].message.contains("`Order` record"),
            "{:?}",
            ds[0].message
        );
    }

    // ── E163/E164 — surfaces removed in v0.3 (#485) ─────────────

    #[test]
    fn resolution_rejects_removed_raw_interpolation() {
        let src = "fn main\n  name = \"world\"\n  say \"hello {!name}\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E163"], "{ds:?}");
        assert_eq!(
            ds[0].message,
            "`{!expr}` raw interpolation was removed in v0.3 with the Html type; use `{expr}` (see CHANGELOG, #485)"
        );
        // The span covers the whole `{!name}`, not just the inner expression.
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "{!name}");
    }

    #[test]
    fn resolution_still_walks_the_raw_interpolation_expression() {
        let src = "fn main\n  say \"{!judge(1)}\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E163", "E160"], "{ds:?}");
    }

    #[test]
    fn resolution_rejects_the_removed_html_type() {
        let src = "endpoint status() -> Html\n  give \"hi\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E164"], "{ds:?}");
        assert_eq!(ds[0].message, "unknown type `Html`");
        assert_eq!(
            ds[0].help.as_deref(),
            Some("the `Html` type was removed in v0.3: endpoints return `Text` (see CHANGELOG, #485)")
        );
    }

    #[test]
    fn resolution_rejects_the_removed_html_type_in_every_type_slot() {
        // Parameter, field, handler payload, contract return and the array
        // form all parse `Html` as a custom type name now.
        let cases = [
            "task t\n  needs doc: Html\n  gives Text\n  do\n    give \"x\"\n",
            "type Page\n  body: Html\n",
            "agent a\n  on ping(p: Html)\n    say \"x\"\n",
            "contract api\n  can fetch(x: Text) -> Html\n",
            "pure p\n  gives Html[]\n  do\n    give \"x\"\n",
            "flow f\n  needs doc: Html\n  gives Text\n  stage s\n    give doc\n",
        ];
        for src in cases {
            assert_eq!(codes(src), vec!["E164"], "{src}");
        }
    }

    #[test]
    fn resolution_rejects_the_removed_html_type_in_a_flow() {
        // #485 review: `flow` needs/gives were skipped by `removed_types`.
        let src = "flow f\n  needs doc: Html\n  gives Text\n  stage s\n    give doc\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E164"], "{ds:?}");
        assert_eq!(ds[0].message, "unknown type `Html`");
    }

    #[test]
    fn resolution_rejects_raw_interpolation_in_a_schedule_prompt() {
        // #485 review: a schedule prompt lives on the declaration, not in a
        // statement body, so E163 used to miss it — and the wake service then
        // dropped the raw part silently.
        let src = "agent a\n  schedule heartbeat\n    when: every 6h\n    mode: spawn\n    prompt: \"hello {!x}\"\n  on start\n    say \"hi\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E163"], "{ds:?}");
        assert_eq!(
            ds[0].message,
            "`{!expr}` raw interpolation was removed in v0.3 with the Html type; use `{expr}` (see CHANGELOG, #485)"
        );
    }

    #[test]
    fn resolution_rejects_raw_interpolation_in_knowledge_paths_and_filters() {
        // The other declaration-level template slots.
        let cases = [
            "agent a\n  knowledge store: \"./kb/{!x}\"\n  on start\n    say \"hi\"\n",
            "agent a\n  subscribe e2 where \"{!x}\"\n  on e\n    say \"hi\"\n",
            "agent a\n  on e\n    requires \"{!x}\"\n    say \"hi\"\n",
        ];
        for src in cases {
            assert_eq!(codes(src), vec!["E163"], "{src}");
        }
    }

    #[test]
    fn resolution_rejects_raw_interpolation_in_give_metadata() {
        // #485 review: `Stmt::Give(e, _)` dropped the `with key: value`
        // metadata, so `{!y}` there was accepted.
        let src = "fn main\n  give \"x\" with tag: \"{!y}\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E163"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "{!y}");
    }

    #[test]
    fn resolution_rejects_raw_interpolation_in_every_statement_slot() {
        // Every statement field that holds an expression, so no template can
        // hide behind a discarded field.
        let cases = [
            ("bind", "fn main\n  x = \"{!y}\"\n"),
            ("say", "fn main\n  say \"{!y}\"\n"),
            ("bare expression", "fn main\n  \"{!y}\"\n"),
            ("give", "fn main\n  give \"{!y}\"\n"),
            ("give metadata", "fn main\n  give \"x\" with tag: \"{!y}\"\n"),
            ("emit argument", "fn main\n  emit Ping(payload: \"{!y}\")\n"),
            (
                "memory update value",
                "agent a\n  memory\n    f: Text\n  on start\n    memory.f = \"{!y}\"\n",
            ),
            (
                "memory update index",
                "agent a\n  memory\n    f: Text\n  on start\n    memory.f[\"{!y}\"] = \"x\"\n",
            ),
            ("forward", "fn main\n  forward \"{!y}\" to out\n"),
            ("learn", "fn main\n  learn \"{!y}\"\n"),
            ("learn category", "fn main\n  learn \"fact\" category: \"{!y}\"\n"),
            (
                "spawn alias",
                "agent w\n  on start\n    say \"hi\"\n\nagent a\n  on start\n    spawn w as \"{!y}\"\n",
            ),
            (
                "spawn confidence cap",
                "agent w\n  on start\n    say \"hi\"\n\nagent a\n  on start\n    spawn w\n      with confidence_cap: \"{!y}\"\n",
            ),
            (
                "spawn memory init",
                "agent w\n  on start\n    say \"hi\"\n\nagent a\n  on start\n    spawn w\n      with memory topic: \"{!y}\"\n",
            ),
            (
                "spawn isolate branch",
                "agent w\n  on start\n    say \"hi\"\n\nagent a\n  on start\n    spawn w\n      isolate worktree \"{!y}\"\n",
            ),
            ("retire target", "fn main\n  retire \"{!y}\"\n"),
            (
                "retire knowledge export",
                "task cleanup\n  do\n    retire\n      with knowledge export: \"{!y}\"\n",
            ),
            ("start timer context", "fn main\n  start beat for \"{!y}\"\n"),
            ("cancel timer context", "fn main\n  cancel beat for \"{!y}\"\n"),
            (
                "match subject",
                "task t\n  gives Text\n  do\n    match \"{!y}\"\n      _ -> give \"x\"\n",
            ),
            (
                "for iterable",
                "task t\n  gives Text\n  do\n    for x in \"{!y}\"\n      give x\n",
            ),
            (
                "if condition",
                "task t\n  gives Text\n  do\n    if \"{!y}\"\n      give \"x\"\n    give \"y\"\n",
            ),
            (
                "requires on fail give",
                "agent a\n  on e\n    requires true on fail: give \"{!y}\"\n    say \"hi\"\n",
            ),
        ];
        for (name, src) in cases {
            let program = crate::parser::parse(src)
                .unwrap_or_else(|e| panic!("{name} failed to parse: {e}\n{src}"));
            let ds = check(&program, "test.forge");
            let got: Vec<&str> = ds.iter().map(|d| d.code).collect();
            assert_eq!(got, vec!["E163"], "{name}: {src}");
        }
    }

    #[test]
    fn resolution_has_no_template_slot_in_plain_name_statements() {
        // `escalate`, `transition` and `reset` carry only plain names; their
        // arms exist so the statement match stays exhaustive.
        let src = "states Phase\n  idle -> idle\n\nagent a\n  lifecycle: Phase\n  on start\n    escalate to lead\n    transition to idle\n    reset beat\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_leaves_a_text_return_alone() {
        let src = "endpoint status() -> Text\n  give \"hi\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_tracks_only_the_last_binding_before_the_match() {
        let src = "task t\n  needs pick: Text\n  gives Text\n  do\n    result = classify pick into [\"Buy\"]\n    result = pick\n    match result\n      Buy -> give \"buy\"\n      _ -> give \"other\"\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    // ── E166 — reserved warden event emissions ────────────────────

    #[test]
    fn resolution_flags_reserved_emit_statement() {
        let src = "agent a\n  on start\n    emit WardenRestarted(warden_name: \"x\")\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E166"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
        assert_eq!(
            ds[0].help.as_deref(),
            Some(
                "the runtime publishes this event; subscribe to it, or declare another event name"
            )
        );
    }

    #[test]
    fn resolution_flags_reserved_emit_in_task_if_fails() {
        let src =
            "task t\n  do\n    say \"ok\"\n  if fails\n    emit WardenEscalated(attempt: 1)\n";
        assert_eq!(codes(src), vec!["E166"], "{:?}", diags(src));
    }

    #[test]
    fn resolution_flags_reserved_emit_in_stuck_policy() {
        let src = "agent a\n  on start\n    say \"hi\"\n  if stuck for 3 turns\n    emit WardenEscalated(terminal: true)\n";
        assert_eq!(codes(src), vec!["E166"], "{:?}", diags(src));
    }

    #[test]
    fn resolution_flags_reserved_session_hook_nested_in_expression() {
        let src = "agent a\n  on start\n    result = [session \"helper\" agent \"x\" prompt \"hi\" on complete -> emit WardenRestarted(warden_name: \"a\")]\n    say result\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E166"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
    }

    #[test]
    fn resolution_flags_each_reserved_session_hook() {
        let src = "agent a\n  on start\n    result = session \"helper\" agent \"x\" prompt \"hi\" on progress -> emit WardenRestarted(warden_name: \"a\") on complete -> emit WardenEscalated(attempt: 1)\n    say result\n";
        assert_eq!(codes(src), vec!["E166", "E166"], "{:?}", diags(src));
    }

    // ── E166/E160 — command env values are walked ──────────────────

    #[test]
    fn resolution_flags_reserved_session_hook_in_command_env() {
        let src = "agent a\n  on start\n    result = command \"echo\" env { X: [session \"helper\" agent \"x\" prompt \"hi\" on complete -> emit WardenRestarted(warden_name: \"a\")] }\n    say result\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E166"], "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "WardenRestarted");
    }

    #[test]
    fn resolution_flags_undeclared_call_in_command_env() {
        let src = "fn main\n  result = command \"echo\" env { X: judge(\"a\") }\n  say result\n";
        assert_eq!(codes(src), vec!["E160"], "{:?}", diags(src));
    }

    #[test]
    fn resolution_leaves_ordinary_command_env_clean() {
        let src = "fn main\n  result = command \"echo\" env { X: \"ok\" }\n  say result\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    #[test]
    fn resolution_walks_recall_and_knowledge_query_arguments() {
        let cases = [
            (
                "recall raw interpolation",
                "fn main\n  r = recall \"{!y}\"\n  give r\n",
                "E163",
            ),
            (
                "knowledge.query raw interpolation",
                "fn main\n  r = knowledge.query(query: \"{!y}\", max_tokens: 10)\n  give r\n",
                "E163",
            ),
            (
                "recall undeclared call",
                "fn main\n  r = recall \"{judge(1)}\"\n  give r\n",
                "E160",
            ),
            (
                "knowledge.query undeclared call",
                "fn main\n  r = knowledge.query(query: \"{judge(1)}\", max_tokens: 10)\n  give r\n",
                "E160",
            ),
        ];
        for (name, src, code) in cases {
            assert_eq!(codes(src), vec![code], "{name}: {:?}", diags(src));
        }
    }

    #[test]
    fn resolution_validates_knowledge_query_arguments_visible_in_source() {
        let cases = [
            (
                "missing max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\")\n  give r\n",
                "max_tokens",
            ),
            (
                "missing query",
                "fn main\n  r = knowledge.query(max_tokens: 10)\n  give r\n",
                "query",
            ),
            (
                "unknown argument",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 10, foo: 1)\n  give r\n",
                "foo",
            ),
            (
                "duplicate argument",
                "fn main\n  r = knowledge.query(query: \"q\", query: \"p\", max_tokens: 10)\n  give r\n",
                "duplicate",
            ),
            (
                "non-Text query",
                "fn main\n  r = knowledge.query(query: 1, max_tokens: 10)\n  give r\n",
                "`query`",
            ),
            (
                "arithmetic non-Text query",
                "fn main\n  r = knowledge.query(query: 1 + 2, max_tokens: 10)\n  give r\n",
                "`query`",
            ),
            (
                "negative max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: -1)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "fractional max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 1.5)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "non-number max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: \"10\")\n  give r\n",
                "`max_tokens`",
            ),
            (
                "computed fractional max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 1 + 1.5)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "infinite max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 1 / 0)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "NaN max_tokens",
                "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 0 / 0)\n  give r\n",
                "`max_tokens`",
            ),
        ];
        for (name, src, needle) in cases {
            let ds = diags(src);
            assert!(!ds.is_empty(), "{name}: expected E014 for {src}");
            assert!(
                ds.iter().all(|d| d.code == "E014"),
                "{name}: unexpected codes {ds:?}"
            );
            assert!(
                ds.iter().any(|d| d.message.contains(needle)),
                "{name}: messages must name {needle}: {ds:?}"
            );
        }
    }

    #[test]
    fn resolution_accepts_valid_knowledge_query_arguments() {
        let src = "fn main\n  r = knowledge.query(query: \"q\", max_tokens: 512)\n  give r\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }
}
