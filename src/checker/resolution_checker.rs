// FORGE resolution checker — issue #496.
//
// E160: a plain call target that resolves to nothing.
// E161: a constructor pattern that can never match the scrutinee.
// E162: a tag pattern whose case differs from the known tag.
// E163: `{!expr}` raw interpolation, removed in v0.3 (#485).
// E164: the `Html` type, removed in v0.3 (#485).
// E168: a plain name that is read before any path can bind it.
// E171: a `give` whose type is certain and cannot be the declared `gives`.
//
// Scrutinees with unknown value sets are never flagged: the checker only
// reasons about values it can prove statically (classify labels, all-literal
// `give`s, and records built by a declared type constructor).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::ast::*;
use crate::diagnostic::Diagnostic;
use crate::resolver::CapabilityRegistry;
use crate::types::{agent_result_fields, from_type_name, ForgeType};

/// Bare `Call` targets the runtime dispatches itself — see `Expr::Call` in
/// `src/runtime/executor.rs`.
pub const BUILTIN_CALLS: &[&str] = &["winning_lines"];

/// Capability / skill namespace receivers the runtime resolves before looking
/// them up in `Env` (see `Expr::MethodCall` in `src/runtime/executor.rs`).
fn runtime_namespaces() -> &'static HashSet<String> {
    static NAMESPACES: OnceLock<HashSet<String>> = OnceLock::new();
    NAMESPACES.get_or_init(|| {
        let mut namespaces: HashSet<String> = CapabilityRegistry::builtin()
            .names()
            .filter_map(|name| name.split_once('.').map(|(ns, _)| ns.to_string()))
            .collect();
        // Skills are a runtime namespace even when none are installed.
        namespaces.insert("skill".to_string());
        namespaces
    })
}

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
    /// Declared `gives` (or endpoint return type) by task/pure/flow name.
    gives: HashMap<String, Vec<ForgeType>>,
    /// Pure/task names whose every `give` is a Text literal → those literals.
    literal_gives: HashMap<String, Vec<String>>,
    /// The file is one source of a multi-file project (it imports a package or
    /// carries a boundary directive), so an unresolved name may be declared in
    /// a sibling source the checker cannot see.
    composed: bool,
    /// `states` declaration name -> every state name in its transitions.
    states: HashMap<String, HashSet<String>>,
    /// Event name -> payload fields known to be bound: fields declared on the
    /// event (or a schedule's `prompt`) when no webhook emits the event, no
    /// emit uses an undeclared label, and this is a complete program rather
    /// than one composed source.
    event_fields: HashMap<String, HashSet<String>>,
    /// Declared pool names — valid as the receiver of `.send(...)`.
    pools: HashSet<String>,
}

impl Index {
    fn build(program: &Program) -> Self {
        let spawn_schedules = spawn_schedule_names(program);
        let mut event_fields: HashMap<String, HashSet<String>> = HashMap::new();
        for name in &spawn_schedules {
            event_fields
                .entry((*name).to_string())
                .or_default()
                .insert("prompt".to_string());
        }
        let mut webhook_emits: HashSet<String> = HashSet::new();
        let mut index = Self {
            callable: HashSet::new(),
            types: BUILTIN_TYPES.iter().map(|s| s.to_string()).collect(),
            gives: HashMap::new(),
            literal_gives: HashMap::new(),
            composed: program.boundary.is_some()
                || program
                    .items
                    .iter()
                    .any(|i| matches!(i.node, TopLevel::Import(_))),
            states: HashMap::new(),
            event_fields: HashMap::new(),
            pools: HashSet::new(),
        };
        for item in &program.items {
            match &item.node {
                TopLevel::Task(d) => {
                    index.callable.insert(d.name.node.clone());
                    if let Some(types) = declared_types(&d.gives) {
                        index.gives.insert(d.name.node.clone(), types);
                    }
                    if let Some(vals) = task_literal_gives(d) {
                        index.literal_gives.insert(d.name.node.clone(), vals);
                    }
                }
                TopLevel::Pure(d) => {
                    index.callable.insert(d.name.node.clone());
                    if let Some(types) = declared_types(&d.gives) {
                        index.gives.insert(d.name.node.clone(), types);
                    }
                    if let Some(vals) = literal_gives_in(&d.body) {
                        index.literal_gives.insert(d.name.node.clone(), vals);
                    }
                }
                TopLevel::Flow(d) => {
                    index.callable.insert(d.name.node.clone());
                    if let Some(types) = declared_types(&d.gives) {
                        index.gives.insert(d.name.node.clone(), types);
                    }
                }
                TopLevel::Pool(d) => {
                    index.callable.insert(d.name.node.clone());
                    index.pools.insert(d.name.node.clone());
                }
                TopLevel::TypeDef(d) => {
                    index.types.insert(d.name.node.clone());
                }
                TopLevel::Agent(d) => {
                    for webhook in &d.webhooks {
                        if let Some(emit) = &webhook.node.emit {
                            webhook_emits.insert(emit.node.clone());
                        }
                    }
                }
                TopLevel::Event(d) => {
                    let fields = event_fields.entry(d.name.node.clone()).or_default();
                    for field in &d.fields {
                        fields.insert(field.node.name.clone());
                    }
                    for (field, _) in runtime_event_fields(&d.name.node, &spawn_schedules) {
                        fields.insert(field.to_string());
                    }
                }
                TopLevel::States(d) => {
                    let states = index.states.entry(d.name.node.clone()).or_default();
                    for transition in &d.transitions {
                        states.insert(transition.node.from.node.clone());
                        states.insert(transition.node.to.node.clone());
                    }
                }
                TopLevel::Endpoint(_)
                | TopLevel::Warden(_)
                | TopLevel::Contract(_)
                | TopLevel::System(_)
                | TopLevel::Import(_)
                | TopLevel::Use(_)
                | TopLevel::FnMain(_) => {}
            };
        }
        let mut opaque_events = webhook_emits;
        crate::checker::emit_checker::for_each_emit(program, |name, args| {
            let Some(fields) = event_fields.get(&name.node) else {
                return;
            };
            let has_undeclared_label = args.iter().any(|arg| {
                arg.node
                    .label
                    .as_ref()
                    .is_some_and(|label| !fields.contains(&label.node))
            });
            if has_undeclared_label {
                opaque_events.insert(name.node.clone());
            }
        });
        if !index.composed {
            index.event_fields = event_fields
                .into_iter()
                .filter(|(event, _)| !opaque_events.contains(event))
                .collect();
        }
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

/// State threaded through one body walk: the names and bound values visible at
/// the current point, the diagnostics sink, and whether E168 applies.
struct Ctx<'a> {
    bindings: HashMap<String, Values>,
    /// Certain type of each visible name, on every path to this point. A name
    /// whose binding differs on some path is absent: unknown, never flagged.
    types: HashMap<String, ForgeType>,
    /// The enclosing declaration's declared `gives`, when it has one.
    expected: Option<Vec<ForgeType>>,
    names: HashSet<String>,
    reported: HashSet<String>,
    check_names: bool,
    event_args: bool,
    pool_args: bool,
    file: &'a str,
    diagnostics: &'a mut Vec<Diagnostic>,
}

impl<'a> Ctx<'a> {
    fn new(
        names: HashSet<String>,
        check_names: bool,
        event_args: bool,
        pool_args: bool,
        file: &'a str,
        diagnostics: &'a mut Vec<Diagnostic>,
    ) -> Self {
        Ctx {
            bindings: HashMap::new(),
            types: HashMap::new(),
            expected: None,
            names,
            reported: HashSet::new(),
            check_names,
            event_args,
            pool_args,
            file,
            diagnostics,
        }
    }

    /// A branch or nested expression gets a copy of the visible names and
    /// bindings, and shares diagnostics. Its reported names start from this
    /// context's set so a name is reported once per body.
    fn fork(&mut self) -> Ctx<'_> {
        Ctx {
            bindings: self.bindings.clone(),
            types: self.types.clone(),
            expected: self.expected.clone(),
            names: self.names.clone(),
            reported: self.reported.clone(),
            check_names: self.check_names,
            event_args: self.event_args,
            pool_args: self.pool_args,
            file: self.file,
            diagnostics: &mut *self.diagnostics,
        }
    }

    /// Run a branch or nested expression in a forked context, merging the names
    /// it reports back into this context's report set and returning its names.
    fn scoped(&mut self, run: impl FnOnce(&mut Ctx<'_>)) -> HashSet<String> {
        let (names, reported) = {
            let mut child = self.fork();
            run(&mut child);
            let Ctx {
                names, reported, ..
            } = child;
            (names, reported)
        };
        self.reported.extend(reported);
        names
    }

    /// Run a branch in a forked context, merging its reported names back and
    /// returning the branch's end-of-branch names and certain types. The
    /// caller intersects the type maps of every path, so a name keeps a type
    /// only when it is bound to that type on every path.
    fn branch(
        &mut self,
        run: impl FnOnce(&mut Ctx<'_>),
    ) -> (HashSet<String>, HashMap<String, ForgeType>) {
        let mut child = self.fork();
        run(&mut child);
        let Ctx {
            names,
            types,
            reported,
            ..
        } = child;
        self.reported.extend(reported);
        (names, types)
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
                let initial_types = param_types(&d.needs);
                let expected = index.gives.get(&d.name.node).cloned();
                let mut body_names = initial.clone();
                let mut body_types = initial_types.clone();
                match &d.body.node {
                    TaskBody::Do(stmts) => {
                        let (names, types) = index.run_body(
                            stmts,
                            initial,
                            initial_types.clone(),
                            expected.clone(),
                            true,
                            file,
                            &mut diagnostics,
                        );
                        body_names = names;
                        body_types = types;
                    }
                    TaskBody::Is(expr) => {
                        let mut ctx = Ctx::new(initial, true, false, false, file, &mut diagnostics);
                        ctx.types = initial_types.clone();
                        ctx.expected = expected.clone();
                        index.expr_with(expr, &mut ctx);
                        index.check_return(expr, &mut ctx);
                    }
                }
                if let Some(if_fails) = &d.if_fails {
                    // The body can fail anywhere, so a name assigned anywhere
                    // in it may or may not have its final binding. Only names
                    // never assigned (parameters) keep their certain type.
                    let mut fail_types = body_types;
                    if let TaskBody::Do(stmts) = &d.body.node {
                        let mut assigned = HashSet::new();
                        collect_bound_names_in_stmts(stmts, &mut assigned);
                        for name in assigned {
                            fail_types.remove(&name);
                        }
                    }
                    index.run_body(
                        if_fails,
                        body_names,
                        fail_types,
                        expected,
                        true,
                        file,
                        &mut diagnostics,
                    );
                }
            }
            TopLevel::Pure(d) => {
                let initial = param_names(&d.needs);
                index.run_body(
                    &d.body,
                    initial,
                    param_types(&d.needs),
                    index.gives.get(&d.name.node).cloned(),
                    true,
                    file,
                    &mut diagnostics,
                );
            }
            TopLevel::Flow(d) => {
                let flow_params = param_names(&d.needs);
                let flow_types = param_types(&d.needs);
                let flow_gives = index.gives.get(&d.name.node).cloned();
                // Only the last wave's `give`s are observable: the runtime
                // keeps the last `give` value it sees, so an earlier stage's
                // `give` is overwritten whenever a later stage gives. If the
                // waves cannot be computed, no stage is checked.
                let final_stages: HashSet<String> =
                    crate::planner::FlowPlanner::dependency_graph(d)
                        .and_then(|graph| crate::planner::FlowPlanner::execution_waves(&graph))
                        .ok()
                        .and_then(|waves| waves.last().cloned())
                        .map(|wave| wave.into_iter().collect())
                        .unwrap_or_default();
                for stage in &d.stages {
                    let mut initial = flow_params.clone();
                    let mut initial_types = flow_types.clone();
                    for needs in &stage.node.needs {
                        initial.insert(needs.node.stage.clone());
                        // A needed stage's result is the stage's exported
                        // record, not a flow parameter of the same name.
                        initial_types.remove(&needs.node.stage);
                    }
                    let expected = if final_stages.contains(&stage.node.name.node) {
                        flow_gives.clone()
                    } else {
                        None
                    };
                    index.run_body(
                        &stage.node.body,
                        initial,
                        initial_types,
                        expected.clone(),
                        true,
                        file,
                        &mut diagnostics,
                    );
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
                let mut stuck_event_args = false;
                let mut stuck_known = !unknown_lifecycle;
                for handler in &d.handlers {
                    let event = &handler.node.event.node;
                    let known = !unknown_lifecycle && index.event_is_known(event);
                    stuck_known &= known;
                    let mut handler_names = agent_names.clone();
                    for param in &handler.node.params {
                        handler_names.insert(param.node.name.clone());
                    }
                    index.add_event_bindings(event, &mut handler_names);
                    if event == "start" {
                        handler_names.remove("event");
                    }
                    if event.ends_with(".expired") {
                        handler_names.remove("event");
                    }
                    if event.ends_with(".expired") && handler.node.params.is_empty() {
                        handler_names.insert("context".to_string());
                    }

                    let event_args = event != "start" && !event.ends_with(".expired");
                    stuck_event_args |= event_args;
                    let mut ctx = Ctx::new(
                        handler_names,
                        known,
                        event_args,
                        true,
                        file,
                        &mut diagnostics,
                    );
                    for requires in &handler.node.requires {
                        index.expr_with(&requires.node.condition, &mut ctx);
                        if let Some(on_fail) = &requires.node.on_fail {
                            if let FailPolicy::Give(expr) = &on_fail.node {
                                index.expr_with(expr, &mut ctx);
                            }
                        }
                    }
                    index.stmts_with(&handler.node.body, &mut ctx);
                    all_handler_names.extend(ctx.names);
                }
                index.decl_exprs(d, file, &mut diagnostics);
                if let Some(stuck) = &d.stuck_policy {
                    let mut ctx = Ctx::new(
                        all_handler_names,
                        stuck_known,
                        stuck_event_args,
                        true,
                        file,
                        &mut diagnostics,
                    );
                    index.stmts_with(&stuck.node.body, &mut ctx);
                }
            }
            TopLevel::Endpoint(d) => {
                let mut initial = param_names(&d.params);
                initial.insert("request".to_string());
                index.run_body(
                    &d.body,
                    initial,
                    param_types(&d.params),
                    declared_types(&d.return_type),
                    true,
                    file,
                    &mut diagnostics,
                );
            }
            TopLevel::FnMain(d) => {
                index.run_body(
                    &d.body,
                    HashSet::new(),
                    HashMap::new(),
                    None,
                    true,
                    file,
                    &mut diagnostics,
                );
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
                }
                let mut ctx = Ctx::new(initial, true, false, false, file, &mut diagnostics);
                for wire in &d.wiring {
                    index.expr_with(wire, &mut ctx);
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
                let event = &subscription.node.event_name.node;
                let known = self.event_is_known(event);
                let mut names = HashSet::from(["memory".to_string()]);
                self.add_event_bindings(event, &mut names);
                let mut ctx = Ctx::new(names, known, false, false, file, diagnostics);
                self.expr_with(filter, &mut ctx);
            }
        }
    }

    /// Fields are only known for declared events, reserved events and
    /// schedules; lifecycle `start` and timer `.expired` events have no
    /// payload fields. A payload for any other event is opaque.
    fn event_is_known(&self, event: &str) -> bool {
        self.event_fields.contains_key(event)
            || reserved_event_fields(event).is_some()
            || event == "start"
            || event.ends_with(".expired")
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
    }

    #[allow(clippy::too_many_arguments)]
    fn run_body(
        &self,
        stmts: &[Spanned<Stmt>],
        names: HashSet<String>,
        initial_types: HashMap<String, ForgeType>,
        expected: Option<Vec<ForgeType>>,
        check_names: bool,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> (HashSet<String>, HashMap<String, ForgeType>) {
        let mut ctx = Ctx::new(names, check_names, false, false, file, diagnostics);
        ctx.types = initial_types;
        ctx.expected = expected;
        self.stmts_with(stmts, &mut ctx);
        (ctx.names, ctx.types)
    }

    /// Certain types at the entry of a loop body. Every name assigned
    /// anywhere in the body can carry a value from an earlier round, so it is
    /// unknown unless its type is the same as the pre-loop binding and as
    /// every end-of-body path (verified by a diagnostics-free probe walk).
    fn loop_entry_types(
        &self,
        body: &[Spanned<Stmt>],
        binding: &str,
        elem_type: Option<&ForgeType>,
        pre_types: &HashMap<String, ForgeType>,
        names: HashSet<String>,
    ) -> HashMap<String, ForgeType> {
        let mut assigned = HashSet::new();
        collect_bound_names_in_stmts(body, &mut assigned);
        // The loop variable is re-bound to an item at the start of every
        // round, so its entry type does not depend on the previous round.
        assigned.remove(binding);
        let mut entry = pre_types.clone();
        match elem_type {
            Some(ty) => {
                entry.insert(binding.to_string(), ty.clone());
            }
            None => {
                entry.remove(binding);
            }
        }
        loop {
            let mut ignored = Vec::new();
            let mut probe = Ctx::new(names.clone(), false, false, false, "", &mut ignored);
            probe.types = entry.clone();
            self.stmts_with(body, &mut probe);
            let mut remove = Vec::new();
            for name in &assigned {
                if let Some(entry_ty) = entry.get(name) {
                    let same = probe
                        .types
                        .get(name)
                        .is_some_and(|end| same_ignoring_size(entry_ty, end));
                    if !same {
                        remove.push(name.clone());
                    }
                }
            }
            if remove.is_empty() {
                break;
            }
            for name in remove {
                entry.remove(&name);
            }
        }
        entry
    }

    fn run_expr_no_names(
        &self,
        expr: &Spanned<Expr>,
        file: &str,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let mut ctx = Ctx::new(HashSet::new(), false, false, false, file, diagnostics);
        self.expr_with(expr, &mut ctx);
    }

    /// E171 — a return value whose type is certain and cannot be the
    /// declaration's `gives`. Unknown types never flag: a false error is
    /// worse than a missed one.
    fn check_return(&self, expr: &Spanned<Expr>, ctx: &mut Ctx) {
        let Some(expected) = &ctx.expected else {
            return;
        };
        let Some(actual) = infer_type(expr, ctx, self) else {
            return;
        };
        if expected
            .iter()
            .any(|declared| type_accepted(&actual, declared))
        {
            return;
        }
        // A string tag (`Draw`, `Player()`) is a value of the declared
        // variant it names: the runtime matches it exactly like a record
        // built by that name.
        if actual == ForgeType::Text {
            if let Some(tag) = string_tag(expr, ctx, self) {
                if expected
                    .iter()
                    .any(|declared| *declared == ForgeType::Named(tag.clone()))
                {
                    return;
                }
            }
        }
        let declared = expected
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" or ");
        ctx.diagnostics.push(
            Diagnostic::error(
                "E171",
                ctx.file,
                format!(
                    "`give` value of type `{actual}` does not match declared `gives {declared}`"
                ),
                expr.span.start..expr.span.end,
                "value given does not match `gives`",
            )
            .with_help(format!(
                "change the `give` value to a `{declared}` or change the declared `gives` type"
            )),
        );
    }

    fn stmts_with(&self, stmts: &[Spanned<Stmt>], ctx: &mut Ctx) {
        for stmt in stmts {
            self.stmt(stmt, ctx);
        }
    }

    /// Walk every expression a statement owns. The match is exhaustive on
    /// purpose: a new statement kind with an expression field cannot be added
    /// without a compile error here, so no template can hide in a discarded
    /// field (`{!expr}` in one would slip past E163).
    fn stmt(&self, stmt: &Spanned<Stmt>, ctx: &mut Ctx) {
        match &stmt.node {
            Stmt::Bind(name, expr) => {
                self.expr_with(expr, ctx);
                match bind_value(expr, self) {
                    Some(values) => ctx.bindings.insert(name.node.clone(), values),
                    None => ctx.bindings.remove(&name.node),
                };
                match infer_type(expr, ctx, self) {
                    Some(ty) => {
                        ctx.types.insert(name.node.clone(), ty);
                    }
                    None => {
                        ctx.types.remove(&name.node);
                    }
                }
                ctx.names.insert(name.node.clone());
            }
            Stmt::Give(e, metas) => {
                self.expr_with(e, ctx);
                self.check_return(e, ctx);
                // `give x with key: value` — metadata values are ordinary
                // expressions, so `{!y}` there must be rejected as well.
                for meta in metas {
                    self.expr_with(&meta.node.value, ctx);
                }
            }
            Stmt::Say(e) | Stmt::ExprStmt(e) => {
                self.expr_with(e, ctx);
            }
            Stmt::MemoryUpdate(_, index, value) => {
                if let Some(i) = index {
                    self.expr_with(i, ctx);
                }
                self.expr_with(value, ctx);
            }
            Stmt::Emit(name, args) => {
                if let Some(diag) =
                    crate::checker::emit_checker::reserved_event_diagnostic(name, ctx.file)
                {
                    ctx.diagnostics.push(diag);
                }
                for arg in args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
            Stmt::Forward(src, dst) => {
                self.expr_with(src, ctx);
                self.expr_with(dst, ctx);
            }
            Stmt::Learn(source, category) => {
                self.learn(source, ctx);
                if let Some(c) = category {
                    self.expr_with(c, ctx);
                }
            }
            Stmt::Match(m) => {
                self.expr_with(&m.subject, ctx);
                let values = scrutinee_values(&m.subject, &ctx.bindings);
                let subject_type = infer_type(&m.subject, ctx, self);
                let exhaustive = m.arms.iter().any(|arm| {
                    matches!(
                        &arm.node.pattern.node,
                        Pattern::Wildcard | Pattern::Binding(_)
                    )
                });
                let mut after = ctx.names.clone();
                let mut maps = Vec::new();
                for arm in &m.arms {
                    self.pattern(&arm.node.pattern, values.as_ref(), &m.subject, ctx);
                    let (names, types) = ctx.branch(|inner| {
                        let mut bound = HashSet::new();
                        collect_pattern_bindings(&arm.node.pattern, &mut bound);
                        collect_pattern_bindings(&arm.node.pattern, &mut inner.names);
                        // A pattern binding shadows any outer binding of the
                        // same name with an unknown type, except a bare arm
                        // binding which binds the subject itself.
                        for name in &bound {
                            inner.types.remove(name);
                        }
                        // A bare binding arm binds the subject itself.
                        if let Pattern::Binding(name) = &arm.node.pattern.node {
                            if let Some(ty) = &subject_type {
                                inner.types.insert(name.clone(), ty.clone());
                            }
                        }
                        self.stmt(&arm.node.body, inner);
                    });
                    after.extend(names);
                    maps.push(types);
                }
                if !exhaustive {
                    // A no-match path keeps the pre-match state.
                    maps.push(ctx.types.clone());
                }
                ctx.names = after;
                ctx.types = intersect_types(maps);
            }
            Stmt::IfElse(ie) => {
                self.expr_with(&ie.condition, ctx);
                let mut after = ctx.names.clone();
                let mut maps = Vec::new();
                let (names, types) = ctx.branch(|branch| self.stmts_with(&ie.then_body, branch));
                after.extend(names);
                maps.push(types);
                for (cond, body) in &ie.else_ifs {
                    self.expr_with(cond, ctx);
                    let (names, types) = ctx.branch(|branch| self.stmts_with(body, branch));
                    after.extend(names);
                    maps.push(types);
                }
                if let Some(body) = &ie.else_body {
                    let (names, types) = ctx.branch(|branch| self.stmts_with(body, branch));
                    after.extend(names);
                    maps.push(types);
                } else {
                    maps.push(ctx.types.clone());
                }
                ctx.names = after;
                ctx.types = intersect_types(maps);
            }
            Stmt::For(f) => {
                self.expr_with(&f.iterable, ctx);
                let elem_type = match infer_type(&f.iterable, ctx, self) {
                    Some(ForgeType::Array(inner, _)) => Some(*inner),
                    _ => None,
                };
                let mut body_names = ctx.names.clone();
                body_names.insert(f.binding.node.clone());
                // The body runs for each item; a binding anywhere in the body
                // can be present from an earlier iteration.
                collect_bound_names_in_stmts(&f.body, &mut body_names);
                let entry_types = self.loop_entry_types(
                    &f.body,
                    &f.binding.node,
                    elem_type.as_ref(),
                    &ctx.types,
                    body_names.clone(),
                );
                let (names, types) = ctx.branch(|body| {
                    body.bindings.remove(&f.binding.node);
                    body.names = body_names;
                    body.types = entry_types;
                    self.stmts_with(&f.body, body);
                });
                ctx.names.extend(names);
                // The loop may run zero times, so only types certain both
                // before the loop and after the body survive.
                ctx.types = intersect_types(vec![types, ctx.types.clone()]);
            }
            Stmt::When(w) => {
                let mut after = ctx.names.clone();
                let mut maps = Vec::new();
                for clause in &w.clauses {
                    let subject = &clause.node.predicate.node.subject;
                    self.check_name_read(&subject.node, subject.span, ctx);
                    let (names, types) = ctx.branch(|body| self.stmt(&clause.node.body, body));
                    after.extend(names);
                    maps.push(types);
                }
                if let Some(else_clause) = &w.else_body {
                    let (names, types) = ctx.branch(|body| self.stmt(&else_clause.node.body, body));
                    after.extend(names);
                    maps.push(types);
                } else {
                    maps.push(ctx.types.clone());
                }
                ctx.names = after;
                ctx.types = intersect_types(maps);
            }
            Stmt::StartTimer { context, .. } | Stmt::CancelTimer { context, .. } => {
                if let Some(c) = context {
                    self.expr_with(c, ctx);
                }
            }
            Stmt::Retire(r) => {
                if let Some(target) = &r.target {
                    self.expr_with(target, ctx);
                }
                if let Some(path) = &r.knowledge_export {
                    self.expr_with(path, ctx);
                }
            }
            Stmt::Spawn(s) => {
                if let Some(alias) = &s.alias {
                    self.expr_with(alias, ctx);
                }
                for option in &s.options {
                    if let Some(e) = spawn_option_expr(&option.node) {
                        self.expr_with(e, ctx);
                    }
                }
                if let Some(binding) = &s.binding {
                    ctx.bindings.remove(&binding.node);
                    ctx.types.remove(&binding.node);
                    ctx.names.insert(binding.node.clone());
                }
            }
            // Plain names with no expression slot: `escalate to x`,
            // `transition to x`, `reset x`.
            Stmt::Escalate(_) | Stmt::TransitionTo(_) | Stmt::ResetTimer(_) => {}
        }
    }

    fn learn(&self, source: &Spanned<LearnSource>, ctx: &mut Ctx) {
        match &source.node {
            LearnSource::Direct(e) | LearnSource::FromDocument(e) => self.expr_with(e, ctx),
            LearnSource::FromInteraction(args) => {
                for arg in args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
        }
    }

    fn check_name_read(&self, name: &str, span: Span, ctx: &mut Ctx) {
        if !ctx.check_names
            || ctx.names.contains(name)
            || name.starts_with(|c: char| c.is_uppercase())
            || (ctx.event_args && is_event_arg_name(name))
            || (ctx.pool_args && is_pool_arg_name(name))
        {
            return;
        }
        if !ctx.reported.insert(name.to_string()) {
            return;
        }
        let diag = undefined_name(name, span, &ctx.names, self.composed, ctx.file);
        ctx.diagnostics.push(diag);
    }

    /// E160 — a plain call whose target resolves to nothing, and E168 — a
    /// plain name read before any path in the same body can bind it.
    fn expr_with(&self, expr: &Spanned<Expr>, ctx: &mut Ctx) {
        if let Expr::Call(call) = &expr.node {
            if !self.is_callable(&call.name.node) {
                ctx.diagnostics
                    .push(undefined_call(&call.name, self, ctx.file));
            }
        }
        self.walk_expr(expr, ctx);
    }

    fn walk_expr(&self, expr: &Spanned<Expr>, ctx: &mut Ctx) {
        match &expr.node {
            Expr::NumberLit(_) | Expr::BoolLit(_) => {}
            Expr::Ident(name) => {
                self.check_name_read(name, expr.span, ctx);
            }
            Expr::TypeAccess(type_name, _) => {
                push_removed_type(type_name, ctx.file, ctx.diagnostics)
            }
            Expr::Template(parts) => {
                for part in parts {
                    match &part.node {
                        TemplatePart::Interp(e) => {
                            self.expr_with(e, ctx);
                        }
                        TemplatePart::RawInterp(e) => {
                            ctx.diagnostics
                                .push(raw_interp_removed(&part.span, ctx.file));
                            // Keep walking so nested E160/E163 surfaces, but
                            // raw interpolation is already rejected as a whole.
                            ctx.scoped(|raw_ctx| {
                                raw_ctx.check_names = false;
                                self.expr_with(e, raw_ctx);
                            });
                        }
                        TemplatePart::Text(_) => {}
                    }
                }
            }
            Expr::Call(c) => {
                for arg in &c.args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
            Expr::Constructor(c) => {
                push_removed_type(&c.type_name, ctx.file, ctx.diagnostics);
                for arg in &c.args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
            Expr::Reason(r) => {
                self.expr_with(&r.prompt, ctx);
            }
            Expr::Classify(c) => {
                self.expr_with(&c.input, ctx);
            }
            Expr::Search(e)
            | Expr::Recall(e)
            | Expr::Exec(e)
            | Expr::Paren(e)
            | Expr::GlobAccess(e) => {
                self.expr_with(e, ctx);
            }
            Expr::Command(c) => {
                self.expr_with(&c.cmd, ctx);
                if let Some(dir) = &c.working_dir {
                    self.expr_with(dir, ctx);
                }
                if let Some(env) = &c.env {
                    for entry in env {
                        self.expr_with(&entry.node.value, ctx);
                    }
                }
            }
            Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
                for arg in args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
            Expr::TryOr(a, b) | Expr::BinOp(a, _, b) | Expr::Index(a, b) => {
                self.expr_with(a, ctx);
                self.expr_with(b, ctx);
            }
            Expr::UnaryOp(_, e) => {
                self.expr_with(e, ctx);
            }
            Expr::FieldAccess(e, _) => {
                if !matches!(&e.node, Expr::Ident(name) if name == "skill") {
                    self.expr_with(e, ctx);
                }
            }
            Expr::Compose(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i == 0 {
                        self.expr_with(item, ctx);
                    } else {
                        ctx.scoped(|pipe_ctx| {
                            pipe_ctx.names.insert("_pipe".to_string());
                            self.expr_with(item, pipe_ctx);
                        });
                    }
                }
            }
            Expr::FanOut(items) | Expr::ArrayLit(items) => {
                for item in items {
                    self.expr_with(item, ctx);
                }
            }
            Expr::MethodCall(inner, _, args) => {
                if let Some((spec, call_args)) = expr.node.knowledge_call() {
                    check_knowledge_call_args(expr, spec, call_args, ctx.file, ctx.diagnostics);
                }
                let exempt_receiver = match &inner.node {
                    Expr::Ident(ns) => is_runtime_namespace(ns) || self.pools.contains(ns),
                    Expr::FieldAccess(target, _) => {
                        matches!(&target.node, Expr::Ident(prefix) if prefix == "skill")
                    }
                    _ => false,
                };
                if !exempt_receiver {
                    self.expr_with(inner, ctx);
                }
                for arg in args {
                    self.expr_with(&arg.node.value, ctx);
                }
            }
            Expr::Session(s) => {
                self.expr_with(&s.name, ctx);
                for e in [&s.agent, &s.prompt, &s.tools, &s.budget]
                    .into_iter()
                    .flatten()
                {
                    self.expr_with(e, ctx);
                }
                {
                    ctx.scoped(|hook_ctx| {
                        hook_ctx.names.insert("it".to_string());
                        for hook in [&s.on_progress, &s.on_complete].into_iter().flatten() {
                            if let Some(diag) =
                                crate::checker::emit_checker::reserved_event_diagnostic(
                                    &hook.node.event,
                                    hook_ctx.file,
                                )
                            {
                                hook_ctx.diagnostics.push(diag);
                            }
                            for arg in &hook.node.args {
                                self.expr_with(&arg.node.value, hook_ctx);
                            }
                        }
                    });
                }
                if let Some(isolate) = &s.isolate {
                    self.expr_with(&isolate.branch, ctx);
                }
            }
            Expr::Find(f) => {
                // `find "spec_{topic}"` — the alias is a template, so any call
                // inside its interpolations still has to resolve.
                if let FindKind::ByAlias(alias) = &f.kind {
                    self.expr_with(alias, ctx);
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
        ctx: &mut Ctx,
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
                    ctx.diagnostics
                        .push(case_mismatch(name, exact, pattern, ctx.file));
                } else if !self.types.contains(name) {
                    ctx.diagnostics
                        .push(impossible_pattern(name, subject, values, pattern, ctx.file));
                }
            }
            Values::Record(type_name) => {
                if type_name != name && !self.types.contains(name) {
                    ctx.diagnostics
                        .push(impossible_pattern(name, subject, values, pattern, ctx.file));
                }
            }
        }
    }
}

fn param_names(params: &[Spanned<Param>]) -> HashSet<String> {
    params.iter().map(|param| param.node.name.clone()).collect()
}

fn is_runtime_namespace(name: &str) -> bool {
    runtime_namespaces().contains(name)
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

/// E014 — validate a knowledge capability call's argument names and every
/// value whose type is visible in the AST. Dynamic values are left to the
/// runtime.
fn check_knowledge_call_args(
    expr: &Spanned<Expr>,
    spec: &'static KnowledgeCallSpec,
    args: &[Spanned<CallArg>],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let caption = format!("invalid {} argument", spec.name);
    let parsed = match parse_knowledge_call_args(spec, args, expr.span) {
        Ok(parsed) => parsed,
        Err(errors) => {
            for err in errors {
                diagnostics.push(Diagnostic::error(
                    "E014",
                    file,
                    err.message,
                    err.span.start..err.span.end,
                    caption.clone(),
                ));
            }
            return;
        }
    };

    for (&(arg_name, kind), arg) in spec.args.iter().zip(parsed) {
        let arg_expr = &arg.node.value;
        let arg_span = arg_expr.span;
        match kind {
            KnowledgeArgKind::Text => {
                if let Some(actual) = static_type(arg_expr) {
                    if actual != "Text" {
                        diagnostics.push(Diagnostic::error(
                            "E014",
                            file,
                            format!(
                                "{}: argument `{arg_name}` must be Text, got {actual}",
                                spec.name
                            ),
                            arg_span.start..arg_span.end,
                            caption.clone(),
                        ));
                    }
                }
            }
            KnowledgeArgKind::WholeNumber => {
                if let Some(n) = static_number_literal(arg_expr) {
                    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
                        diagnostics.push(Diagnostic::error(
                            "E014",
                            file,
                            format!(
                                "{}: argument `{arg_name}` must be a non-negative integer, got {n}",
                                spec.name
                            ),
                            arg_span.start..arg_span.end,
                            caption.clone(),
                        ));
                    }
                } else if let Some(actual) = static_type(arg_expr) {
                    if actual != "Number" {
                        diagnostics.push(Diagnostic::error(
                            "E014",
                            file,
                            format!(
                                "{}: argument `{arg_name}` must be a Number, got {actual}",
                                spec.name
                            ),
                            arg_span.start..arg_span.end,
                            caption.clone(),
                        ));
                    }
                }
            }
        }
    }
}

/// Syntactic type for E014 knowledge arguments. Deliberately separate from
/// [`infer_type`]: dynamic names and calls are left to the runtime, and an
/// array literal with unknown element type still reports `Array` here, so
/// folding the two would change E014 diagnostics.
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

/// The declared type of a `gives` or endpoint return slot, or `None` when
/// the declaration has none. `Boolean` is the reference's spelling of the
/// `Bool` value (the parser keeps it a custom name), so it is normalised
/// here and in [`param_types`]. A built-in type with no runtime value of its
/// own (`Results`, `Report`, ...) accepts anything, so the whole declaration
/// is unknown and unchecked.
fn declared_types(ot: &Option<Spanned<OutputType>>) -> Option<Vec<ForgeType>> {
    let ot = ot.as_ref()?;
    // A removed type (`Html`, E164) already rejects the declaration; do not
    // pile a `gives` mismatch on top of it.
    if ot.node.types.iter().any(|t| contains_removed_type(&t.node)) {
        return None;
    }
    let types: Vec<ForgeType> = ot
        .node
        .types
        .iter()
        .map(|t| forge_type_of(&t.node))
        .collect();
    if types.iter().any(contains_opaque_builtin) {
        return None;
    }
    Some(types)
}

fn contains_removed_type(ty: &TypeName) -> bool {
    match ty {
        TypeName::Custom(name) => REMOVED_TYPES.iter().any(|(removed, _)| *removed == name),
        TypeName::Array(inner, _) => contains_removed_type(inner),
        _ => false,
    }
}

fn forge_type_of(ty: &TypeName) -> ForgeType {
    match from_type_name(ty) {
        ForgeType::Named(name) if name == "Boolean" => ForgeType::Bool,
        other => other,
    }
}

/// Built-in type names the runtime has no value of its own for: of the
/// grammar's built-ins only `Text`, `Number`, `Bool` and `AgentResult` are
/// distinct runtime values (`Value::Text`, `Value::Number`, `Value::Bool`
/// and the typed `AgentResult` record). The rest are language-level names
/// whose producers return `Text`, lists or plain records, so a declared
/// `gives` naming one accepts any value and is treated as unknown.
fn is_opaque_builtin(ty: &ForgeType) -> bool {
    matches!(
        ty,
        ForgeType::Results
            | ForgeType::Report
            | ForgeType::Intent
            | ForgeType::Classification
            | ForgeType::Summary
            | ForgeType::Failure
            | ForgeType::Conversation
            | ForgeType::Profile
            | ForgeType::SearchResults
            | ForgeType::Request
            | ForgeType::Response
            | ForgeType::Headers
    )
}

fn contains_opaque_builtin(ty: &ForgeType) -> bool {
    match ty {
        ForgeType::Array(inner, _) => contains_opaque_builtin(inner),
        other => is_opaque_builtin(other),
    }
}

fn param_types(params: &[Spanned<Param>]) -> HashMap<String, ForgeType> {
    params
        .iter()
        .filter(|param| {
            !contains_removed_type(&param.node.type_name.node)
                && !contains_opaque_builtin(&forge_type_of(&param.node.type_name.node))
        })
        .map(|param| {
            (
                param.node.name.clone(),
                forge_type_of(&param.node.type_name.node),
            )
        })
        .collect()
}

/// Type equality ignoring array sizes: the runtime never enforces a declared
/// size on a value (`winning_lines` reads any array, `memory` defaults
/// aside), so `Text[9]` and `Text[]` are the same certain type here.
fn same_ignoring_size(a: &ForgeType, b: &ForgeType) -> bool {
    match (a, b) {
        (ForgeType::Array(inner_a, _), ForgeType::Array(inner_b, _)) => {
            same_ignoring_size(inner_a, inner_b)
        }
        _ => a == b,
    }
}

/// Whether a certain value type can be handed over for a declared type.
/// Declarations naming an opaque built-in ([`is_opaque_builtin`]) are already
/// unknown and accept anything; for the rest, only the distinctions the
/// runtime actually carries are enforced: `Text`, `Number` and `Bool` are
/// distinct `Value` variants, arrays match on element type, and a record
/// matches its own name.
fn type_accepted(actual: &ForgeType, declared: &ForgeType) -> bool {
    same_ignoring_size(actual, declared)
}

/// The types of the end-of-branch maps that hold on every path: a name
/// keeps its type only when every path binds it to that same type.
fn intersect_types(maps: Vec<HashMap<String, ForgeType>>) -> HashMap<String, ForgeType> {
    let mut iter = maps.into_iter();
    let Some(mut acc) = iter.next() else {
        return HashMap::new();
    };
    for map in iter {
        acc.retain(|name, ty| map.get(name) == Some(ty));
    }
    acc
}

/// The variant name a string-tag expression hands over: an unbound bare
/// uppercase name (`Draw`) or a no-argument uppercase call (`Player()`) that
/// is not a declared callable. A string literal is not a tag — `"Draw"` is
/// just `Text`.
fn string_tag(expr: &Spanned<Expr>, ctx: &Ctx, index: &Index) -> Option<String> {
    match &expr.node {
        Expr::Paren(inner) => string_tag(inner, ctx, index),
        Expr::Ident(name)
            if name.starts_with(|c: char| c.is_uppercase()) && !ctx.names.contains(name) =>
        {
            Some(name.clone())
        }
        Expr::Call(c)
            if c.args.is_empty()
                && !index.callable.contains(&c.name.node)
                && c.name.node.starts_with(|ch: char| ch.is_uppercase()) =>
        {
            Some(c.name.node.clone())
        }
        _ => None,
    }
}

/// The certain type of an expression, if the runtime can only hand over one.
/// Follows bindings, parameters and calls with a declared `gives`. Anything
/// whose value depends on an oracle, a capability, a field of an unknown
/// record or a path-dependent binding is unknown (`None`). `pipe` carries the
/// shadowed `_pipe` binding inside `>>`: `None` means not shadowed,
/// `Some(None)` means shadowed with an unknown type.
fn infer_type(expr: &Spanned<Expr>, ctx: &Ctx, index: &Index) -> Option<ForgeType> {
    infer_type_with_pipe(expr, ctx, index, None)
}

fn infer_type_with_pipe(
    expr: &Spanned<Expr>,
    ctx: &Ctx,
    index: &Index,
    pipe: Option<Option<&ForgeType>>,
) -> Option<ForgeType> {
    match &expr.node {
        Expr::Paren(inner) => infer_type_with_pipe(inner, ctx, index, pipe),
        Expr::NumberLit(_) => Some(ForgeType::Number),
        Expr::BoolLit(_) => Some(ForgeType::Bool),
        Expr::Template(_) => Some(ForgeType::Text),
        Expr::Ident(name) => {
            if name == "_pipe" {
                // The runtime's `>>` binds `_pipe` through `Env::bind`, which
                // can overwrite an outer binding of the same name in place,
                // so an outer `_pipe` is never certain outside the pipe's own
                // shadowed value.
                return pipe.and_then(|bound| bound.cloned());
            }
            if let Some(ty) = ctx.types.get(name) {
                return Some(ty.clone());
            }
            // A name that may be bound on some path has an unknown value;
            // only an unbound uppercase name is a variant tag (`Value::Text`).
            if ctx.names.contains(name) {
                return None;
            }
            name.starts_with(|c: char| c.is_uppercase())
                .then_some(ForgeType::Text)
        }
        Expr::ArrayLit(elems) => {
            let mut iter = elems.iter();
            let first = infer_type_with_pipe(iter.next()?, ctx, index, pipe)?;
            if iter.all(|elem| {
                infer_type_with_pipe(elem, ctx, index, pipe)
                    .is_some_and(|ty| same_ignoring_size(&ty, &first))
            }) {
                Some(ForgeType::Array(Box::new(first), None))
            } else {
                None
            }
        }
        Expr::UnaryOp(op, inner) => match op.node {
            // `not` falls back to truthiness at runtime, so it is always Bool.
            UnaryOp::Not => Some(ForgeType::Bool),
            UnaryOp::Neg => (infer_type_with_pipe(inner, ctx, index, pipe)
                == Some(ForgeType::Number))
            .then_some(ForgeType::Number),
        },
        Expr::BinOp(a, op, b) => match op.node {
            // Comparisons and boolean operators always produce `Value::Bool`.
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Gt
            | BinOp::Le
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => Some(ForgeType::Bool),
            BinOp::Add => match (
                infer_type_with_pipe(a, ctx, index, pipe),
                infer_type_with_pipe(b, ctx, index, pipe),
            ) {
                (Some(ForgeType::Number), Some(ForgeType::Number)) => Some(ForgeType::Number),
                (Some(ForgeType::Text), Some(ForgeType::Text)) => Some(ForgeType::Text),
                (Some(ForgeType::Array(inner, _)), Some(ForgeType::Array(other, _)))
                    if same_ignoring_size(&inner, &other) =>
                {
                    Some(ForgeType::Array(inner, None))
                }
                _ => None,
            },
            BinOp::Sub | BinOp::Mul | BinOp::Div => {
                let left_number =
                    infer_type_with_pipe(a, ctx, index, pipe) == Some(ForgeType::Number);
                let right_number =
                    infer_type_with_pipe(b, ctx, index, pipe) == Some(ForgeType::Number);
                // Division by a literal zero always errors and never hands a
                // value over, so it has no certain result type.
                if left_number
                    && right_number
                    && !(op.node == BinOp::Div && static_number_literal(b) == Some(0.0))
                {
                    Some(ForgeType::Number)
                } else {
                    None
                }
            }
        },
        // A constructor always builds a record of its named type, including
        // the built-in record types (`AgentResult`, `Failure`, ...).
        Expr::Constructor(c) => Some(forge_type_of(&c.type_name.node)),
        Expr::Call(c) => {
            // The runtime dispatches declared callables before tags and
            // builtins, ignoring any local or parameter of the same name.
            if index.callable.contains(&c.name.node) {
                return index.gives.get(&c.name.node).and_then(|gives| {
                    // A union `gives` hands over one member, but which one is
                    // not certain.
                    (gives.len() == 1).then(|| gives[0].clone())
                });
            }
            if c.name.node.starts_with(|ch: char| ch.is_uppercase()) {
                // No-arg uppercase call: a string tag. With args: a tagged
                // record of that name.
                return Some(if c.args.is_empty() {
                    ForgeType::Text
                } else {
                    ForgeType::Named(c.name.node.clone())
                });
            }
            if c.name.node == "winning_lines" {
                // Missing cells fall back to Text "_"; only a Text board makes
                // every element of every line certainly Text.
                let first = c.args.first()?;
                return match infer_type_with_pipe(&first.node.value, ctx, index, pipe) {
                    Some(ForgeType::Array(inner, _)) if *inner == ForgeType::Text => {
                        Some(ForgeType::Array(
                            Box::new(ForgeType::Array(Box::new(ForgeType::Text), None)),
                            None,
                        ))
                    }
                    _ => None,
                };
            }
            None
        }
        Expr::TypeAccess(type_name, variant) => Some(
            if matches!(type_name.node, TypeName::AgentResult) && variant.node == "default" {
                ForgeType::AgentResult
            } else {
                // `Intent.unknown` and friends hand over the variant name as Text.
                ForgeType::Text
            },
        ),
        Expr::FieldAccess(base, field) => match infer_type_with_pipe(base, ctx, index, pipe) {
            // Arrays support len/length/count; Text only len/length.
            Some(ForgeType::Array(_, _))
                if matches!(field.node.as_str(), "len" | "length" | "count") =>
            {
                Some(ForgeType::Number)
            }
            Some(ForgeType::Text) if matches!(field.node.as_str(), "len" | "length") => {
                Some(ForgeType::Number)
            }
            Some(ForgeType::AgentResult) => agent_result_fields()
                .into_iter()
                .find(|(name, _)| *name == field.node.as_str())
                .map(|(_, ty)| ty),
            _ => None,
        },
        Expr::Index(base, _) => match infer_type_with_pipe(base, ctx, index, pipe) {
            Some(ForgeType::Array(inner, _)) => Some(*inner),
            _ => None,
        },
        Expr::TryOr(a, b) => {
            let left = infer_type_with_pipe(a, ctx, index, pipe)?;
            let right = infer_type_with_pipe(b, ctx, index, pipe)?;
            same_ignoring_size(&left, &right).then_some(left)
        }
        Expr::Compose(parts) => {
            let first = parts.first()?;
            let mut current = infer_type_with_pipe(first, ctx, index, pipe);
            for part in &parts[1..] {
                let next = infer_type_with_pipe(part, ctx, index, Some(current.as_ref()));
                current = next;
            }
            current
        }
        Expr::FanOut(parts) => {
            let mut iter = parts.iter();
            let first = infer_type_with_pipe(iter.next()?, ctx, index, pipe)?;
            if iter.all(|part| {
                infer_type_with_pipe(part, ctx, index, pipe)
                    .is_some_and(|ty| same_ignoring_size(&ty, &first))
            }) {
                Some(ForgeType::Array(Box::new(first), None))
            } else {
                None
            }
        }
        Expr::GlobAccess(inner) => infer_type_with_pipe(inner, ctx, index, pipe),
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
    composed: bool,
    file: &str,
) -> Diagnostic {
    let closest = names
        .iter()
        .map(|candidate| (edit_distance(name, candidate), 0u8, candidate.as_str()))
        .chain(
            runtime_namespaces()
                .iter()
                .filter(|candidate| candidate.as_str() != name)
                .map(|candidate| (edit_distance(name, candidate), 1u8, candidate.as_str())),
        )
        .filter(|(distance, _, _)| *distance <= 2)
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)))
        .map(|(_, _, candidate)| candidate);
    let mut help = match closest {
        Some(closest) => format!("did you mean `{closest}`?"),
        None => format!("bind `{name}` before reading it"),
    };
    if composed {
        help.push(' ');
        help.push_str(PROJECT_HINT);
    }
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

    // ── E168 — undeclared name reads ─────────────────────────────

    #[test]
    fn resolution_refuses_every_undeclared_name_form_from_the_issue() {
        let cases = [
            "task show\n  gives Text\n  do\n    give nothing\n",
            "task t\n  gives Number\n  do\n    x = nothing + 1\n    give x\n",
            "fn main\n  say nothing\n",
            "task t\n  gives Text\n  do\n    give \"{nothing}\"\n",
            "fn main\n  say nothing.field\n",
            "fn main\n  say nothing.method()\n",
            "fn main\n  say clock.now()\n",
            "fn main\n  say time.now()\n",
        ];
        for src in cases {
            let ds = diags(src);
            assert_eq!(codes(src), vec!["E168"], "{src}: {ds:?}");
            assert!(ds[0].message.contains("undeclared name"), "{src}: {ds:?}");
        }
    }

    #[test]
    fn resolution_checks_names_in_every_body_kind() {
        let cases = [
            (
                "task do",
                "task t\n  gives Text\n  do\n    give missing\n",
            ),
            ("task is", "task t\n  is missing\n"),
            (
                "task if fails",
                "task t\n  do\n    say \"ok\"\n  if fails\n    say missing\n",
            ),
            (
                "pure",
                "pure p\n  gives Text\n  do\n    give missing\n",
            ),
            ("flow stage", "flow f\n  stage s\n    give missing\n"),
            (
                "agent requires",
                "event Ping\n  n: Number\n\nagent a\n  on Ping\n    requires missing > 0 on fail: silent\n    say n\n",
            ),
            (
                "agent handler body",
                "event Ping\n  n: Number\n\nagent a\n  on Ping\n    say missing\n",
            ),
            (
                "stuck policy",
                "agent a\n  on start\n    say \"ok\"\n  if stuck for 3 turns\n    say missing\n",
            ),
            (
                "endpoint",
                "endpoint status() -> Text\n  give missing\n",
            ),
            ("fn main", "fn main\n  say missing\n"),
            (
                "timer handler",
                "agent a\n  timer beat: 5s\n  on start\n    start beat\n  on beat.expired\n    say missing\n",
            ),
            (
                "session hook",
                "agent a\n  on start\n    result = session \"helper\" agent \"claude\" prompt \"hi\" on complete -> emit Done(missing)\n    say result\n",
            ),
        ];
        for (label, src) in cases {
            let ds = diags(src);
            assert_eq!(codes(src), vec!["E168"], "{label}: {ds:?}");
            assert!(ds[0].message.contains("missing"), "{label}: {ds:?}");
        }
    }

    #[test]
    fn resolution_accepts_names_in_scope() {
        let cases = [
            (
                "parameter",
                "task t\n  needs value: Text\n  gives Text\n  do\n    give value\n",
            ),
            (
                "memory",
                "agent a\n  memory\n    note: Text\n  on start\n    say memory.note\n",
            ),
            (
                "lifecycle and state name",
                "states Phase\n  idle -> ready\n\nagent a\n  lifecycle: Phase\n  on start\n    say lifecycle\n    say idle\n    say ready\n",
            ),
            (
                "event field",
                "event Ping\n  n: Number\n\nagent a\n  on Ping\n    say n\n",
            ),
            (
                "loop variable",
                "task t\n  gives Number\n  do\n    total = 0\n    for n in [1, 2]\n      total = total + n\n    give total\n",
            ),
            (
                "pattern binding",
                "task t\n  needs input: Text\n  gives Text\n  do\n    match input\n      value -> give value\n      _ -> give \"none\"\n",
            ),
            (
                "pipe binding",
                "pure identity\n  needs x: Text\n  gives Text\n  do\n    give x\n\ntask t\n  gives Text\n  do\n    give \"a\" >> identity(_pipe)\n",
            ),
            (
                "spawn binding",
                "agent worker\n  on start\n    say \"hi\"\n\nfn main\n  child = spawn worker as \"room\"\n  say child\n",
            ),
            (
                "pool",
                "task Worker\n  needs input: Text\n  gives Text\n  do\n    give input\n\npool workers\n  workers: Worker * 2\n  strategy: all\n\nfn main\n  say workers.send(\"go\", \"x\")\n",
            ),
            (
                "namespace",
                "fn main\n  say text.to_number(\"1\")\n",
            ),
            (
                "bound on one path only",
                "task t\n  needs cond: Bool\n  gives Text\n  do\n    if cond\n      x = \"yes\"\n    else\n      say \"no\"\n    give x\n",
            ),
            (
                "bound in an earlier loop pass",
                "task t\n  gives Text\n  do\n    for item in [1, 2]\n      say previous\n      previous = item\n    give \"done\"\n",
            ),
        ];
        for (label, src) in cases {
            let ds = diags(src);
            assert!(ds.is_empty(), "{label}: {ds:?}");
        }
    }

    #[test]
    fn resolution_refuses_reads_before_their_binding() {
        let cases = [
            (
                "read before binding",
                "task t\n  gives Text\n  do\n    say later\n    later = \"x\"\n    give \"ok\"\n",
                "later",
            ),
            (
                "own name on the right side",
                "task t\n  gives Number\n  do\n    x = x + 1\n    give x\n",
                "x",
            ),
        ];
        for (label, src, name) in cases {
            let ds = diags(src);
            assert_eq!(codes(src), vec!["E168"], "{label}: {ds:?}");
            assert!(
                ds[0].message.contains(&format!("`{name}`")),
                "{label}: {ds:?}"
            );
        }
    }

    #[test]
    fn resolution_reports_an_undeclared_name_once_per_body() {
        let src = "task t\n  gives Text\n  do\n    say ghost\n    say ghost\n    give \"ok\"\n  if fails\n    say ghost\n";
        let ds = diags(src);
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert!(
            ds.iter()
                .all(|d| d.code == "E168" && d.message.contains("ghost")),
            "{ds:?}"
        );
    }

    #[test]
    fn resolution_suggests_names_in_scope_and_runtime_namespaces() {
        let scoped = "task greet\n  needs name: Text\n  gives Text\n  do\n    give nmae\n";
        let ds = diags(scoped);
        assert_eq!(codes(scoped), vec!["E168"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `name`?"));

        let namespace = "fn main\n  say txt\n";
        let ds = diags(namespace);
        assert_eq!(codes(namespace), vec!["E168"], "{ds:?}");
        assert_eq!(ds[0].help.as_deref(), Some("did you mean `text`?"));
    }

    #[test]
    fn resolution_ignores_declared_event_fields_when_payload_is_opaque() {
        let cases = [
            (
                "emit carries an undeclared label",
                "event Order\n  id: Text\n\nagent a\n  subscribe Order\n  on Order(id: Text)\n    say \"{id} {note}\"\n\nagent b\n  on start\n    emit Order(id: \"1\", note: \"n\")\n\nsystem s\n  use\n    a: a\n    b: b\n",
            ),
            (
                "session hook emit carries an undeclared label",
                "event Order\n  id: Text\n\nagent a\n  on Order\n    say note\n\nagent b\n  on start\n    s = session \"helper\" agent \"claude\" prompt \"hi\" on complete -> emit Order(note: \"n\")\n    say s\n",
            ),
            (
                "webhook emits the event",
                "event Order\n  id: Text\n\nagent a\n  webhook hook\n    mode: spawn\n    emit: Order\n  on Order\n    say note\n",
            ),
            (
                "composed source may have sibling emits",
                "#! boundary: server\n\nevent Order\n  id: Text\n\nagent a\n  on Order\n    say note\n",
            ),
        ];
        for (label, src) in cases {
            let ds = diags(src);
            assert!(ds.is_empty(), "{label}: {ds:?}");
        }
    }

    #[test]
    fn resolution_checks_declared_event_fields_when_emits_use_declared_labels() {
        let src = "event Order\n  id: Text\n\nagent a\n  on Order\n    say id\n    say bogus\n\nagent b\n  on start\n    emit Order(id: \"1\")\n\nsystem s\n  use\n    a: a\n    b: b\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("`bogus`"), "{ds:?}");
    }

    #[test]
    fn resolution_skips_names_for_agent_with_undeclared_lifecycle() {
        let src = "agent cross\n  lifecycle: MissingPhase\n  on start\n    requires lifecycle == idle on fail: silent\n    say lifecycle\n    say idle\n  if stuck for 3 turns\n    say idle\n";
        let ds = diags(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn resolution_composed_help_points_at_merge() {
        let src = "#! boundary: server\n\nfn main\n  r = workers.send(\"x\")\n  say r\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E168"], "{ds:?}");
        let help = ds[0].help.as_deref().expect("help");
        assert!(
            help.starts_with("bind `workers` before reading it"),
            "{help}"
        );
        assert!(help.contains("--merge"), "{help}");
        assert!(help.contains("--manifest forge.project.toml"), "{help}");
    }

    #[test]
    fn resolution_accepts_names_bound_only_at_runtime() {
        let cases = [
            (
                "uppercase variant",
                "fn main\n  say Continue\n",
            ),
            (
                "type access variant",
                "fn main\n  say AgentResult.default\n",
            ),
            (
                "when subject",
                "task t\n  needs ready: Bool\n  gives Text\n  do\n    when ready.sure -> give \"yes\"\n    else -> give \"no\"\n",
            ),
            (
                "constructor pattern binding",
                "type Box\n  value: Text\n\ntask t\n  gives Text\n  do\n    b = Box(\"x\")\n    match b\n      Box(v) -> give v\n      _ -> give \"none\"\n",
            ),
            (
                "pure parameter",
                "pure identity\n  needs value: Text\n  gives Text\n  do\n    give value\n",
            ),
            (
                "flow parameters and stage record",
                "flow f\n  needs input: Text\n  gives Text\n  stage first\n    give input\n  stage second\n    needs first.out\n    give first\n",
            ),
            (
                "endpoint request and parameter",
                "endpoint status(id: Text) -> Text\n  give \"{id} {request}\"\n",
            ),
            (
                "handler parameter and positional args",
                "event Ping\n  n: Number\n\nagent a\n  on Ping(n: Number)\n    say \"{n} {arg0}\"\n",
            ),
            (
                "subscribe filter payload field and memory",
                "event Order\n  id: Text\n\nagent a\n  memory\n    threshold: Number\n  subscribe Order where id == \"1\" and memory.threshold >= 0\n  on Order\n    say id\n",
            ),
            (
                "timer handler context",
                "agent a\n  timer beat: 5s\n  on start\n    start beat\n  on beat.expired\n    say context\n",
            ),
            (
                "timer handler parameter",
                "agent a\n  timer beat: 5s\n  on start\n    start beat\n  on beat.expired(value: Text)\n    say value\n",
            ),
            (
                "stuck policy memory, lifecycle and state",
                "states Phase\n  idle -> ready\n\nagent a\n  lifecycle: Phase\n  memory\n    note: Text\n  on start\n    say \"ok\"\n  if stuck for 3 turns\n    say \"{memory.note} {lifecycle} {idle}\"\n",
            ),
            (
                "session hook it",
                "agent a\n  on start\n    result = session \"helper\" agent \"claude\" prompt \"hi\" on complete -> emit Done(it)\n    say result\n",
            ),
            (
                "system wiring aliases",
                "agent a\n  on start\n    say \"a\"\n\nagent b\n  on start\n    say \"b\"\n\nsystem s\n  use\n    x: a\n    y: b\n  x >> y\n",
            ),
            (
                "memory update",
                "agent a\n  memory\n    note: Text\n  on start\n    memory.note = \"x\"\n    say memory.note\n",
            ),
            (
                "skill namespace receiver",
                "fn main\n  say skill.demo.run()\n",
            ),
        ];
        for (label, src) in cases {
            let ds = diags(src);
            assert!(ds.is_empty(), "{label}: {ds:?}");
        }
    }

    #[test]
    fn resolution_accepts_pool_arg_underscore_and_event_args_in_handlers() {
        let src = "event Work\n  n: Text\n\nagent worker\n  on Work\n    say arg_0\n    say arg0\n\npool team\n  workers: worker * 1\n  strategy: all\n\nfn main\n  team.send(\"Work\", \"hello\")\n";
        let ds = diags(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn resolution_accepts_approval_response_runtime_fields() {
        let src = "event ApprovalResponse\n  note: Text\n\nagent approver\n  on ApprovalResponse\n    say \"{request_id} {approved} {comment} {note}\"\n";
        let ds = diags(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn resolution_requires_declared_approval_response_for_runtime_fields() {
        let src = "agent a\n  schedule ApprovalResponse\n    when: every 1h\n    mode: spawn\n    prompt: \"p\"\n  on ApprovalResponse\n    say request_id\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("request_id"), "{ds:?}");
    }

    #[test]
    fn resolution_accepts_and_rejects_arg_names_by_handler_kind() {
        let accepted = [
            (
                "event handler",
                "event Ping\n  n: Text\n\nagent a\n  on Ping\n    say \"{arg0} {arg_0}\"\n",
            ),
            (
                "start pool arg",
                "agent a\n  on start\n    say arg_0\n",
            ),
            (
                "pool dispatches start",
                "agent worker\n  on start\n    say \"got {arg_0}\"\n    give arg_0\n\npool team\n  workers: worker * 1\n  strategy: fastest\n\nfn main\n  r = team.send(\"start\", \"hello\")\n  say \"result {r}\"\n",
            ),
            (
                "expired pool arg",
                "agent a\n  timer beat: 5s\n  on start\n    start beat\n  on beat.expired\n    say arg_0\n",
            ),
        ];
        for (label, src) in accepted {
            let ds = diags(src);
            assert!(ds.is_empty(), "{label}: {ds:?}");
        }
        let reported = [
            ("start arg0", "agent a\n  on start\n    say arg0\n", "arg0"),
            (
                "expired arg1",
                "agent a\n  timer beat: 5s\n  on start\n    start beat\n  on beat.expired\n    say arg1\n",
                "arg1",
            ),
        ];
        for (label, src, name) in reported {
            let ds = diags(src);
            assert_eq!(codes(src), vec!["E168"], "{label}: {ds:?}");
            assert!(
                ds[0].message.contains(&format!("`{name}`")),
                "{label}: {ds:?}"
            );
        }
    }

    #[test]
    fn resolution_accepts_handler_args_in_stuck_policy() {
        let cases = [
            (
                "event argN",
                "event Ping\n  n: Number\n\nagent a\n  subscribe Ping\n  on start\n    emit Ping(n: 1)\n  on Ping\n    say \"got {arg0}\"\n    emit Ping(n: 1)\n    give \"same\"\n  if stuck for 2 turns\n    say \"stuck {arg0}\"\n    retire\n\nsystem s\n  use\n    a: a\n",
            ),
            (
                "pool arg_N",
                "event Ping\n  n: Number\n\nagent a\n  subscribe Ping\n  on start\n    emit Ping(n: 1)\n  on Ping\n    say \"got {arg_0}\"\n    emit Ping(n: 1)\n    give \"same\"\n  if stuck for 2 turns\n    say \"stuck {arg_0}\"\n    retire\n\npool p\n  workers: a * 1\n  strategy: all\n\nsystem s\n  use\n    t: p\n",
            ),
        ];
        for (label, src) in cases {
            let ds = diags(src);
            assert!(ds.is_empty(), "{label}: {ds:?}");
        }
    }

    #[test]
    fn resolution_skips_stuck_policy_names_when_a_handler_payload_is_unknown() {
        let src = "event Order\n  id: Text\n\nagent a\n  subscribe Order\n  on start\n    emit Order(id: \"1\", note: \"x\")\n  on Order\n    say \"got {arg0}\"\n    emit Order(id: \"1\")\n    give \"same\"\n  if stuck for 2 turns\n    say \"stuck {note}\"\n    retire\n\nsystem s\n  use\n    a: a\n";
        let ds = diags(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn resolution_reports_unknown_names_in_stuck_policy() {
        let src = "event Ping\n  n: Number\n\nagent a\n  subscribe Ping\n  on Ping\n    say \"got {arg0}\"\n    give \"same\"\n  if stuck for 2 turns\n    say \"stuck {ghost}\"\n    retire\n\nsystem s\n  use\n    a: a\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("`ghost`"), "{ds:?}");
    }

    #[test]
    fn resolution_reports_undeclared_names_inside_try_or() {
        let src = "task t\n  gives Text\n  do\n    give try missing or \"fallback\"\n";
        let ds = diags(src);
        assert_eq!(codes(src), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("`missing`"), "{ds:?}");
    }

    #[test]
    fn resolution_forward_target_is_a_name_read() {
        let accepted =
            "agent a\n  on start\n    x = \"a\"\n    target = \"sink\"\n    forward x to target\n";
        assert!(diags(accepted).is_empty(), "{:?}", diags(accepted));

        let reported = "agent a\n  on start\n    x = \"a\"\n    forward x to sink\n";
        let ds = diags(reported);
        assert_eq!(codes(reported), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("`sink`"), "{ds:?}");
    }

    #[test]
    fn resolution_system_wiring_binds_only_aliases() {
        let accepted = "agent a\n  on start\n    say \"a\"\n\nagent b\n  on start\n    say \"b\"\n\nsystem s\n  use\n    x: a\n    y: b\n  x >> y\n";
        assert!(diags(accepted).is_empty(), "{:?}", diags(accepted));

        let reported =
            "agent a\n  on start\n    say \"a\"\n\nsystem s\n  use\n    x: a\n  x >> a\n";
        let ds = diags(reported);
        assert_eq!(codes(reported), vec!["E168"], "{ds:?}");
        assert!(ds[0].message.contains("`a`"), "{ds:?}");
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
            (
                "forward",
                "fn main\n  out = \"x\"\n  forward \"{!y}\" to out\n",
            ),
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
                "knowledge.list raw interpolation",
                "fn main\n  r = knowledge.list(query: \"{!y}\", limit: 5)\n  give r\n",
                "E163",
            ),
            (
                "knowledge.open raw interpolation",
                "fn main\n  r = knowledge.open(id: \"{!y}\", max_tokens: 10)\n  give r\n",
                "E163",
            ),
            (
                "knowledge.supersede raw interpolation",
                "fn main\n  r = knowledge.supersede(id: \"x\", content: \"{!y}\")\n  give r\n",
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
            (
                "knowledge.list undeclared call",
                "fn main\n  r = knowledge.list(query: \"{judge(1)}\", limit: 5)\n  give r\n",
                "E160",
            ),
            (
                "knowledge.open undeclared call",
                "fn main\n  r = knowledge.open(id: \"{judge(1)}\", max_tokens: 10)\n  give r\n",
                "E160",
            ),
            (
                "knowledge.supersede undeclared call",
                "fn main\n  r = knowledge.supersede(id: \"x\", content: \"{judge(1)}\")\n  give r\n",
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

    #[test]
    fn resolution_validates_knowledge_list_and_open_arguments_visible_in_source() {
        let cases = [
            (
                "list missing limit",
                "fn main\n  r = knowledge.list(query: \"q\")\n  give r\n",
                "limit",
            ),
            (
                "list missing query",
                "fn main\n  r = knowledge.list(limit: 5)\n  give r\n",
                "query",
            ),
            (
                "list unknown argument",
                "fn main\n  r = knowledge.list(query: \"q\", limit: 5, foo: 1)\n  give r\n",
                "foo",
            ),
            (
                "list duplicate argument",
                "fn main\n  r = knowledge.list(query: \"q\", query: \"p\", limit: 5)\n  give r\n",
                "duplicate",
            ),
            (
                "list non-Text query",
                "fn main\n  r = knowledge.list(query: 1, limit: 5)\n  give r\n",
                "`query`",
            ),
            (
                "list negative limit",
                "fn main\n  r = knowledge.list(query: \"q\", limit: -1)\n  give r\n",
                "`limit`",
            ),
            (
                "list fractional limit",
                "fn main\n  r = knowledge.list(query: \"q\", limit: 1.5)\n  give r\n",
                "`limit`",
            ),
            (
                "list non-number limit",
                "fn main\n  r = knowledge.list(query: \"q\", limit: \"5\")\n  give r\n",
                "`limit`",
            ),
            (
                "list infinite limit",
                "fn main\n  r = knowledge.list(query: \"q\", limit: 1 / 0)\n  give r\n",
                "`limit`",
            ),
            (
                "list NaN limit",
                "fn main\n  r = knowledge.list(query: \"q\", limit: 0 / 0)\n  give r\n",
                "`limit`",
            ),
            (
                "open missing max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\")\n  give r\n",
                "max_tokens",
            ),
            (
                "open missing id",
                "fn main\n  r = knowledge.open(max_tokens: 10)\n  give r\n",
                "id",
            ),
            (
                "open unknown argument",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 10, foo: 1)\n  give r\n",
                "foo",
            ),
            (
                "open duplicate argument",
                "fn main\n  r = knowledge.open(id: \"x\", id: \"y\", max_tokens: 10)\n  give r\n",
                "duplicate",
            ),
            (
                "open non-Text id",
                "fn main\n  r = knowledge.open(id: 1, max_tokens: 10)\n  give r\n",
                "`id`",
            ),
            (
                "open negative max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: -1)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "open fractional max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 1.5)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "open non-number max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: \"10\")\n  give r\n",
                "`max_tokens`",
            ),
            (
                "open infinite max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 1 / 0)\n  give r\n",
                "`max_tokens`",
            ),
            (
                "open NaN max_tokens",
                "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 0 / 0)\n  give r\n",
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
    fn resolution_accepts_valid_knowledge_list_and_open_arguments() {
        for src in [
            "fn main\n  r = knowledge.list(query: \"q\", limit: 5)\n  give r\n",
            "fn main\n  r = knowledge.open(id: \"x\", max_tokens: 512)\n  give r\n",
        ] {
            assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
        }
    }

    #[test]
    fn resolution_validates_knowledge_supersede_arguments_visible_in_source() {
        let cases = [
            (
                "missing content",
                "fn main\n  r = knowledge.supersede(id: \"x\")\n  give r\n",
                "content",
            ),
            (
                "missing id",
                "fn main\n  r = knowledge.supersede(content: \"c\")\n  give r\n",
                "id",
            ),
            (
                "unknown argument",
                "fn main\n  r = knowledge.supersede(id: \"x\", content: \"c\", foo: 1)\n  give r\n",
                "foo",
            ),
            (
                "duplicate argument",
                "fn main\n  r = knowledge.supersede(id: \"x\", id: \"y\", content: \"c\")\n  give r\n",
                "duplicate",
            ),
            (
                "non-Text id",
                "fn main\n  r = knowledge.supersede(id: 1, content: \"c\")\n  give r\n",
                "`id`",
            ),
            (
                "non-Text content",
                "fn main\n  r = knowledge.supersede(id: \"x\", content: 1)\n  give r\n",
                "`content`",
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
    fn resolution_accepts_valid_knowledge_supersede_arguments() {
        let src = "fn main\n  r = knowledge.supersede(id: \"x\", content: \"new\")\n  give r\n";
        assert_eq!(codes(src), Vec::<&str>::new(), "{:?}", diags(src));
    }

    // ── E171 — `give` against declared `gives` ─────────────────

    fn e171_count(src: &str) -> usize {
        diags(src).iter().filter(|d| d.code == "E171").count()
    }

    fn assert_e171(src: &str) {
        assert_eq!(
            e171_count(src),
            1,
            "expected one E171 for:\n{src}\n{:?}",
            diags(src)
        );
    }

    fn assert_no_e171(src: &str) {
        assert_eq!(
            e171_count(src),
            0,
            "expected no E171 for:\n{src}\n{:?}",
            diags(src)
        );
    }

    #[test]
    fn e171_flags_literal_mismatches_and_accepts_matches() {
        assert_no_e171("pure f\n  gives Number\n  do\n    give 42\n");
        assert_e171("pure f\n  gives Text\n  do\n    give 42\n");
        assert_no_e171("pure f\n  gives Bool\n  do\n    give true\n");
        assert_e171("pure f\n  gives Text\n  do\n    give true\n");
        // `Boolean` is the reference's spelling of `Bool`.
        assert_no_e171("pure f\n  gives Boolean\n  do\n    give false\n");
        assert_e171("pure f\n  gives Boolean\n  do\n    give 42\n");
        assert_no_e171("pure f\n  needs name: Text\n  gives Text\n  do\n    give \"hi {name}\"\n");
        assert_e171("pure f\n  gives Number\n  do\n    give \"hi\"\n");
        assert_e171("task g\n  gives Number\n  do\n    give \"abc\"\n");
    }

    #[test]
    fn e171_flags_comparison_and_arithmetic_mismatches() {
        assert_no_e171("pure f\n  gives Bool\n  do\n    give 1 < 2\n");
        assert_e171("pure f\n  gives Text\n  do\n    give 1 < 2\n");
        assert_no_e171("pure f\n  needs a: Bool, b: Bool\n  gives Bool\n  do\n    give a and b\n");
        assert_e171("pure f\n  gives Text\n  do\n    give not true\n");
        assert_no_e171("pure f\n  gives Number\n  do\n    give 1 + 2 * 3\n");
        assert_e171("pure f\n  gives Text\n  do\n    give 1 + 2\n");
        // Text + Text is Text at runtime, so it mismatches a Number gives.
        assert_e171("pure f\n  gives Number\n  do\n    give \"a\" + \"b\"\n");
        // `"a" - 1` has no certain type (the runtime errors), so it is unknown.
        assert_no_e171("pure f\n  gives Number\n  do\n    give \"a\" - 1\n");
    }

    #[test]
    fn e171_flags_array_literal_mismatches() {
        assert_no_e171("pure f\n  gives Text[]\n  do\n    give [\"a\", \"b\"]\n");
        assert_e171("pure f\n  gives Number[]\n  do\n    give [\"a\"]\n");
        // Array sizes are never enforced at runtime.
        assert_no_e171("pure f\n  gives Text[9]\n  do\n    give [\"a\", \"b\"]\n");
        // Mixed and empty literals have no certain element type.
        assert_no_e171("pure f\n  gives Bool\n  do\n    give [1, \"a\"]\n");
        assert_no_e171("pure f\n  gives Bool\n  do\n    give []\n");
    }

    #[test]
    fn e171_flags_constructor_and_union_mismatches() {
        assert_no_e171(
            "type Player\n  name: Text\n\npure f\n  gives Player\n  do\n    give Player(name: \"ada\")\n",
        );
        assert_e171(
            "type Player\n  name: Text\n\npure f\n  gives Text\n  do\n    give Player(name: \"ada\")\n",
        );
        assert_no_e171(
            "pure f\n  gives AgentResult\n  do\n    give AgentResult(plan: \"x\", confidence: 0.5)\n",
        );
        assert_e171("pure f\n  gives Text\n  do\n    give AgentResult(plan: \"x\")\n");
        assert_no_e171("pure f\n  gives Ok or Err\n  do\n    give Ok(1)\n");
        assert_e171("pure f\n  gives Ok or Err\n  do\n    give Nope(1)\n");
        assert_e171("pure f\n  gives Ok or Err\n  do\n    give 42\n");
        // A no-arg uppercase call is a string tag at runtime, and a tag is
        // a value of the declared variant it names.
        assert_no_e171("pure f\n  gives Text\n  do\n    give Player()\n");
        assert_no_e171("pure f\n  gives Player\n  do\n    give Player()\n");
        assert_e171("pure f\n  gives Winner\n  do\n    give Player()\n");
        assert_e171("pure f\n  gives Player\n  do\n    give \"Player\"\n");
        assert_no_e171("pure f\n  gives Text\n  do\n    give Continue\n");
        assert_no_e171("pure f\n  gives Text\n  do\n    give Intent.unknown\n");
        assert_e171("pure f\n  gives Number\n  do\n    give Intent.unknown\n");
    }

    #[test]
    fn e171_follows_needs_parameters_and_calls() {
        assert_no_e171("pure f\n  needs x: Number\n  gives Number\n  do\n    give x\n");
        assert_e171("pure f\n  needs x: Number\n  gives Text\n  do\n    give x\n");
        // Array sizes are ignored when a parameter is given back.
        assert_no_e171("pure f\n  needs scores: Text[9]\n  gives Text[]\n  do\n    give scores\n");
        assert_e171("pure f\n  needs scores: Text[9]\n  gives Text\n  do\n    give scores\n");
        assert_no_e171(
            "pure inner\n  gives Text\n  do\n    give \"x\"\n\npure outer\n  gives Text\n  do\n    give inner()\n",
        );
        assert_e171(
            "pure inner\n  gives Text\n  do\n    give \"x\"\n\npure outer\n  gives Number\n  do\n    give inner()\n",
        );
        assert_e171("flow f\n  gives Text\n\n  stage s\n    give 42\n");
        assert_no_e171("flow f\n  gives Text\n\n  stage s\n    give \"x\"\n");
        // Only the last wave's `give` is observable: an earlier stage's
        // `give` is overwritten by a later stage's, so it is not checked.
        assert_no_e171(
            "flow f\n  gives Text\n\n  stage first\n    give 42\n\n  stage last\n    needs first.x\n    give \"done\"\n",
        );
        assert_e171(
            "flow f\n  gives Text\n\n  stage first\n    give 42\n\n  stage last\n    needs first.x\n    give 42\n",
        );
        assert_e171("endpoint health() -> Text\n  give 42\n");
        assert_no_e171("endpoint health() -> Text\n  give \"ok\"\n");
        // A union `gives` on the callee hands over one member, not a certain one.
        assert_no_e171(
            "pure inner\n  gives Text or Number\n  do\n    give \"x\"\n\npure outer\n  gives Text\n  do\n    give inner()\n",
        );
    }

    #[test]
    fn e171_follows_certain_bindings_and_rebindings() {
        assert_no_e171("pure f\n  gives Number\n  do\n    x = 42\n    give x\n");
        assert_e171("pure f\n  gives Text\n  do\n    x = 42\n    give x\n");
        // The last binding wins.
        assert_no_e171("pure f\n  gives Text\n  do\n    x = 42\n    x = \"s\"\n    give x\n");
        assert_e171("pure f\n  gives Number\n  do\n    x = 42\n    x = \"s\"\n    give x\n");
        // Binding from an unknown source makes the name unknown.
        assert_no_e171(
            "task f\n  needs q: Text\n  gives Number\n  do\n    x = reason \"{q}\"\n    give x\n",
        );
    }

    #[test]
    fn e171_opaque_builtin_types_accept_anything() {
        // Built-in type names with no runtime value of their own are unknown:
        // a declared `gives` naming one accepts any given value, and a
        // parameter of that type is unknown too.
        for ty in [
            "Results",
            "Report",
            "Intent",
            "Classification",
            "Summary",
            "Failure",
            "Conversation",
            "Profile",
            "SearchResults",
            "Request",
            "Response",
            "Headers",
        ] {
            for val in ["42", "true", "\"x\"", "[1, 2]", "Player()"] {
                assert_no_e171(&format!("pure f\n  gives {ty}\n  do\n    give {val}\n"));
            }
            assert_no_e171(&format!("pure f\n  gives {ty}[]\n  do\n    give 42\n"));
            assert_no_e171(&format!(
                "pure f\n  needs r: {ty}\n  gives Number\n  do\n    give r\n"
            ));
        }
        // A call to a declaration whose `gives` contains an opaque built-in
        // is unknown, so the caller cannot be ruled out.
        assert_no_e171(
            "pure inner\n  gives Report\n  do\n    give \"x\"\n\npure outer\n  gives Number\n  do\n    give inner()\n",
        );
        assert_e171("pure f\n  gives Number\n  do\n    give Intent.unknown\n");
    }

    #[test]
    fn e171_unknown_forms_give_no_diagnostic() {
        assert_no_e171("task f\n  gives Number\n  do\n    give reason \"hi\"\n");
        assert_no_e171(
            "task f\n  needs q: Text\n  gives Number\n  do\n    give classify q into [\"a\"]\n",
        );
        assert_no_e171("task f\n  gives Number\n  do\n    give exec \"ls\"\n");
        assert_no_e171(
            "task f\n  gives Number\n  do\n    give session \"x\" agent \"claude\" prompt \"p\"\n",
        );
        // Capabilities are unknown.
        assert_no_e171("task f\n  gives Number\n  do\n    give data.get(\"k\")\n");
        // Fields of records whose schema this checker does not know.
        assert_no_e171(
            "type Player\n  name: Text\n\npure f\n  needs p: Player\n  gives Number\n  do\n    give p.name\n",
        );
        // A loop variable of an unknown array.
        assert_no_e171(
            "task f\n  gives Number\n  do\n    for item in data.get(\"k\")\n      give item\n",
        );
        // A call with no declared `gives`.
        assert_no_e171(
            "pure inner\n  do\n    give \"x\"\n\npure outer\n  gives Number\n  do\n    give inner()\n",
        );
        // No declared `gives` at all.
        assert_no_e171("pure f\n  do\n    give 42\n");
    }

    #[test]
    fn e171_flags_index_len_and_pattern_bindings() {
        assert_no_e171("pure f\n  needs board: Text[9]\n  gives Text\n  do\n    give board[0]\n");
        assert_e171("pure f\n  needs board: Text[9]\n  gives Number\n  do\n    give board[0]\n");
        assert_no_e171("pure f\n  needs name: Text\n  gives Number\n  do\n    give name.len\n");
        assert_e171("pure f\n  needs name: Text\n  gives Text\n  do\n    give name.len\n");
        assert_no_e171(
            "pure f\n  needs x: Text\n  gives Text\n  do\n    match x\n      v -> give v\n",
        );
        assert_e171(
            "pure f\n  needs x: Text\n  gives Number\n  do\n    match x\n      v -> give v\n",
        );
    }

    #[test]
    fn e171_paths_require_certainty_on_every_path() {
        // Bound to different types on different paths: unknown after the join.
        assert_no_e171(
            "pure f\n  needs c: Bool\n  gives Text\n  do\n    x = 42\n    if c\n      x = \"s\"\n    else\n      x = \"t\"\n    give x\n",
        );
        // No `else`: the fall-through path keeps the old binding.
        assert_no_e171(
            "pure f\n  needs c: Bool\n  gives Number\n  do\n    x = 42\n    if c\n      x = \"s\"\n    give x\n",
        );
        // Shadowing inside a branch is checked against the branch binding.
        assert_e171(
            "pure f\n  needs c: Bool\n  gives Number\n  do\n    x = 42\n    if c\n      x = \"s\"\n      give x\n    give x\n",
        );
        // Same type bound on every path stays certain.
        assert_e171(
            "pure f\n  needs c: Bool\n  gives Number\n  do\n    x = 42\n    if c\n      x = \"s\"\n    else\n      x = \"t\"\n    give x\n",
        );
        // Nested blocks: the mismatch is inside an if inside a for.
        assert_e171(
            "pure f\n  needs c: Bool\n  gives Number\n  do\n    for item in [1, 2]\n      if c\n        give \"x\"\n",
        );
        // A `when` branch is a path too.
        assert_e171(
            "task f\n  needs q: Text\n  gives Number\n  do\n    r = reason \"{q}\"\n    when r.sure -> give \"ok\"\n    else -> give 1\n",
        );
        // A loop may run zero times: the body binding is not certain after it.
        assert_no_e171(
            "pure f\n  gives Number\n  do\n    for item in [1]\n      x = \"s\"\n    give x\n",
        );
        // Loop variable of a certain array is certain in the body.
        assert_e171("pure f\n  gives Text\n  do\n    for item in [1, 2]\n      give item\n");
        assert_no_e171("pure f\n  gives Number\n  do\n    for item in [1, 2]\n      give item\n");
    }

    #[test]
    fn e171_loop_body_entry_is_unknown_after_an_earlier_round() {
        // A type before the loop is not certain for the body: an earlier
        // round may have changed it.
        assert_no_e171(
            "pure f\n  needs xs: Number[]\n  gives Text\n  do\n    x = 1\n    for i in xs\n      if i > 1\n        give x\n      x = \"a\"\n    give \"end\"\n",
        );
        // Same type on every assignment stays certain.
        assert_e171(
            "pure f\n  gives Text\n  do\n    x = 1\n    for i in [1, 2]\n      x = 2\n      give x\n",
        );
        // Assignments nested in if/match bodies count as assignments in the
        // loop body.
        assert_no_e171(
            "pure f\n  needs c: Bool\n  gives Text\n  do\n    x = 1\n    for i in [1, 2]\n      if c\n        x = \"a\"\n      give x\n",
        );
        assert_no_e171(
            "pure f\n  needs s: Text\n  gives Text\n  do\n    x = 1\n    for i in [1, 2]\n      if i > 1\n        give x\n      match s\n        x -> say x\n    give \"end\"\n",
        );
        // A spawn/session binding in the body is assigned in the loop too.
        assert_no_e171(
            "task f\n  gives Text\n  do\n    s = 1\n    for i in [1]\n      s = spawn helper\n      give s\n",
        );
    }

    #[test]
    fn e171_if_fails_only_keeps_names_never_assigned_in_the_body() {
        // The body can fail anywhere, so a name assigned in it is unknown in
        // `if fails`, even when the end of the body has a certain type.
        assert_no_e171(
            "task f\n  gives Number\n  do\n    x = 1\n    r = exec \"false\"\n    x = \"late\"\n  if fails\n    give x\n",
        );
        assert_no_e171("task f\n  gives Number\n  do\n    x = 1\n  if fails\n    give x\n");
        // Names never assigned in the body keep their parameter type.
        assert_no_e171(
            "task f\n  needs n: Number\n  gives Number\n  do\n    say \"work\"\n  if fails\n    give n\n",
        );
        assert_e171(
            "task f\n  needs n: Number\n  gives Text\n  do\n    say \"work\"\n  if fails\n    give n\n",
        );
        assert_no_e171(
            "task f\n  needs n: Number\n  gives Number\n  do\n    n = \"late\"\n  if fails\n    give n\n",
        );
    }

    #[test]
    fn e171_flow_stage_needs_shadow_a_same_named_parameter() {
        // A needed stage's result is its exported record, not a flow
        // parameter of the same name.
        assert_no_e171(
            "flow f\n  needs a: Number\n  gives Text\n\n  stage a\n    x = \"hi\"\n    give \"stage\"\n\n  stage b\n    needs a.x\n    give a\n",
        );
        // Without `needs`, the flow parameter is still the parameter.
        assert_e171("flow f\n  needs a: Number\n  gives Text\n\n  stage b\n    give a\n");
    }

    #[test]
    fn e171_infer_type_checks_runtime_shapes() {
        // Field access: arrays have len/length/count; Text only len/length.
        assert_no_e171("pure f\n  needs xs: Text[]\n  gives Number\n  do\n    give xs.len\n");
        assert_e171("pure f\n  needs xs: Text[]\n  gives Text\n  do\n    give xs.len\n");
        assert_no_e171("pure f\n  needs s: Text\n  gives Text\n  do\n    give s.count\n");

        // winning_lines falls back to Text "_" for missing cells, so only a
        // Text board has a certain result type.
        assert_no_e171(
            "pure f\n  needs board: Text[9]\n  gives Text[]\n  do\n    give winning_lines(board)[0]\n",
        );
        assert_e171(
            "pure f\n  needs board: Text[9]\n  gives Number[]\n  do\n    give winning_lines(board)[0]\n",
        );
        assert_no_e171(
            "pure f\n  needs board: Number[9]\n  gives Number[]\n  do\n    give winning_lines(board)[0]\n",
        );

        // Compose binds `_pipe` in a fresh scope; it shadows an outer
        // parameter or local of the same name.
        assert_no_e171("pure f\n  needs _pipe: Text\n  gives Number\n  do\n    give 1 >> _pipe\n");
        assert_e171("pure f\n  needs _pipe: Text\n  gives Number\n  do\n    give \"a\" >> _pipe\n");
        // `>>` can overwrite an outer `_pipe` in place, so an outer `_pipe`
        // is not certain after a composition.
        assert_no_e171(
            "pure f\n  needs _pipe: Text\n  gives Number\n  do\n    x = 1 >> 2\n    give _pipe\n",
        );
        // Division by a literal zero never hands a value over.
        assert_no_e171("pure f\n  gives Text\n  do\n    broken = 1 / 0\n    give broken\n");
        assert_no_e171("pure f\n  gives Text\n  do\n    give 1 / 0\n");

        // Glob access returns the inner value unchanged.
        assert_no_e171("pure f\n  needs x: Number\n  gives Number\n  do\n    give x.*\n");
        assert_e171("pure f\n  needs x: Number\n  gives Text\n  do\n    give x.*\n");

        // TryOr and FanOut keep only the types certain on every result.
        assert_no_e171("pure f\n  gives Number\n  do\n    give try 1 or 2\n");
        assert_e171("pure f\n  gives Text\n  do\n    give try 1 or 2\n");
        assert_no_e171("pure f\n  gives Text\n  do\n    give try 1 or \"a\"\n");
        assert_no_e171("pure f\n  gives Number[]\n  do\n    give (1 | 2)\n");
        assert_e171("pure f\n  gives Text[]\n  do\n    give (1 | 2)\n");

        // A call resolves the declared callable even when a parameter or
        // local has the same name; an uppercase call to a declared callable
        // is not a string tag.
        assert_e171(
            "pure inner\n  gives Number\n  do\n    give 7\n\npure outer\n  needs inner: Text\n  gives Text\n  do\n    give inner()\n",
        );
        assert_no_e171(
            "pure inner\n  gives Number\n  do\n    give 7\n\npure outer\n  needs inner: Text\n  gives Number\n  do\n    give inner()\n",
        );
        assert_e171(
            "pure Foo\n  gives Text\n  do\n    give \"hello\"\n\npure outer\n  gives Foo\n  do\n    give Foo()\n",
        );
        // A bound uppercase name is not an unbound variant tag.
        assert_e171("pure f\n  needs Player: Text\n  gives Player\n  do\n    give Player\n");
    }

    #[test]
    fn e171_message_names_actual_and_declared_types() {
        let ds = diags("pure f\n  gives Text\n  do\n    give 42\n");
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E171");
        assert!(ds[0].message.contains("`Number`"), "{}", ds[0].message);
        assert!(ds[0].message.contains("`gives Text`"), "{}", ds[0].message);
    }
}
