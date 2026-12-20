// FORGE command gate checker — issue #484
// A `command`/`exec` result is an unchecked claim about the outside world:
// until the body dispatches it, no oracle may decide in its place (#431).
// Dataflow tracking mirrors `uncertain_checker`, with a different taint.

use std::collections::{HashMap, HashSet};

use crate::ast::{Expr, Program, Spanned, SpawnOption, Stmt, TaskBody, TemplatePart, TopLevel};
use crate::diagnostic::Diagnostic;

// ── Public API ──────────────────────────────────────────────────

pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                if let TaskBody::Do(stmts) = &d.body.node {
                    check_stmts(stmts, file, &mut diagnostics);
                }
            }
            TopLevel::Flow(d) => {
                for stage in &d.stages {
                    check_stmts(&stage.node.body, file, &mut diagnostics);
                }
            }
            TopLevel::Agent(d) => {
                for handler in &d.handlers {
                    check_stmts(&handler.node.body, file, &mut diagnostics);
                }
            }
            TopLevel::FnMain(d) => check_stmts(&d.body, file, &mut diagnostics),
            _ => {}
        }
    }

    diagnostics
}

// ── Unchecked tracking ──────────────────────────────────────────

/// A command result is tracked by origin, not by the variable name that holds
/// it: `out = check.stdout` keeps the origin created by `check = command ...`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginKind {
    /// Foreground `command`: exposes `.success` / `.exit_code`.
    CommandRecord,
    /// `exec`: returns `Text`; only confidence dispatch clears it.
    Exec,
}

#[derive(Clone, Debug)]
struct Origin {
    name: String,
    kind: OriginKind,
}

#[derive(Clone, Debug, Default)]
struct BindingInfo {
    /// Active unchecked origins that flow into this value.
    origins: HashSet<usize>,
    /// Set when the value is the whole command/exec result itself (or an alias
    /// of one), so confidence dispatch on this name is a real gate.
    intact: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct State {
    bindings: HashMap<String, BindingInfo>,
    /// Origins not yet cleared in this path.
    active: HashSet<usize>,
}

fn check_stmts(stmts: &[Spanned<Stmt>], file: &str, diagnostics: &mut Vec<Diagnostic>) {
    let mut state = State::default();
    let mut origins: Vec<Origin> = Vec::new();

    for stmt in stmts {
        check_stmt(stmt, &mut state, &mut origins, file, diagnostics);
    }
}

fn check_stmt(
    stmt: &Spanned<Stmt>,
    state: &mut State,
    origins: &mut Vec<Origin>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match &stmt.node {
        Stmt::Bind(name, expr) => {
            check_call_sites(expr, state, origins, file, diagnostics);
            check_oracle_prompts(expr, state, origins, file, diagnostics);
            let name_str = name.node.clone();
            // Evaluate the right-hand side before replacing the previous
            // binding of this name.
            let binding = match command_binding(expr) {
                Some(Binding::CommandRecord) => {
                    let id = new_origin(origins, &name_str, OriginKind::CommandRecord);
                    state.active.insert(id);
                    BindingInfo {
                        origins: [id].into_iter().collect(),
                        intact: Some(id),
                    }
                }
                Some(Binding::Exec) => {
                    let id = new_origin(origins, &name_str, OriginKind::Exec);
                    state.active.insert(id);
                    BindingInfo {
                        origins: [id].into_iter().collect(),
                        intact: Some(id),
                    }
                }
                // Background handles are checked through `command.status`.
                Some(Binding::BackgroundHandle) => BindingInfo::default(),
                None => {
                    let mut set = HashSet::new();
                    collect_value_origins(expr, state, origins.as_slice(), &mut set);
                    BindingInfo {
                        origins: set,
                        intact: intact_alias_origin(expr, state),
                    }
                }
            };
            state.bindings.insert(name_str, binding);
        }
        Stmt::Give(expr, metas) => {
            check_call_sites(expr, state, origins, file, diagnostics);
            check_oracle_prompts(expr, state, origins, file, diagnostics);
            emit_sink_origins(expr, expr, state, origins, file, diagnostics);
            // `give "ok" with detail: x.stdout` promotes the metadata too.
            for meta in metas {
                let value = &meta.node.value;
                check_call_sites(value, state, origins, file, diagnostics);
                check_oracle_prompts(value, state, origins, file, diagnostics);
                emit_sink_origins(value, value, state, origins, file, diagnostics);
            }
        }
        Stmt::Emit(_name, args) => {
            for arg in args {
                let value = &arg.node.value;
                check_call_sites(value, state, origins, file, diagnostics);
                check_oracle_prompts(value, state, origins, file, diagnostics);
                emit_sink_origins(value, value, state, origins, file, diagnostics);
            }
        }
        Stmt::MemoryUpdate(_field, _index, value) => {
            // `memory.out = x.stdout` and `memory.out[i] = x.stdout` both store
            // the value for later decisions.
            check_call_sites(value, state, origins, file, diagnostics);
            check_oracle_prompts(value, state, origins, file, diagnostics);
            emit_sink_origins(value, value, state, origins, file, diagnostics);
        }
        Stmt::When(when) => {
            // `when x.sure` / `.unsure` / `.unreliable` on the intact command
            // result (or an alias of the whole result) is the confidence gate.
            // A rendered template is not a result and never clears.
            for clause in &when.clauses {
                let subject = &clause.node.predicate.node.subject.node;
                clear_confidence_dispatch(subject, state);
            }
            let baseline = state.clone();
            let mut branches = Vec::new();
            for clause in &when.clauses {
                let mut branch = baseline.clone();
                check_stmt(&clause.node.body, &mut branch, origins, file, diagnostics);
                branches.push(branch);
            }
            if let Some(else_clause) = &when.else_body {
                let mut branch = baseline.clone();
                check_stmt(
                    &else_clause.node.body,
                    &mut branch,
                    origins,
                    file,
                    diagnostics,
                );
                branches.push(branch);
            } else {
                branches.push(baseline);
            }
            *state = join_states(branches);
        }
        Stmt::Match(m) => {
            // A branch on `.success` / `.exit_code` is the deterministic gate.
            check_call_sites(&m.subject, state, origins, file, diagnostics);
            check_oracle_prompts(&m.subject, state, origins, file, diagnostics);
            let mut reads = HashSet::new();
            collect_gate_origins(&m.subject, state, origins, &mut reads);
            for id in reads {
                state.active.remove(&id);
            }
            let baseline = state.clone();
            let mut branches = Vec::new();
            for arm in &m.arms {
                let mut branch = baseline.clone();
                check_stmt(&arm.node.body, &mut branch, origins, file, diagnostics);
                branches.push(branch);
            }
            *state = if branches.is_empty() {
                baseline
            } else {
                join_states(branches)
            };
        }
        Stmt::IfElse(ie) => {
            // The gate counts for both branches and for every statement
            // after the `if`, so clear before walking any body.
            check_call_sites(&ie.condition, state, origins, file, diagnostics);
            check_oracle_prompts(&ie.condition, state, origins, file, diagnostics);
            let mut reads = HashSet::new();
            collect_gate_origins(&ie.condition, state, origins, &mut reads);
            for (cond, _) in &ie.else_ifs {
                check_call_sites(cond, state, origins, file, diagnostics);
                check_oracle_prompts(cond, state, origins, file, diagnostics);
                collect_gate_origins(cond, state, origins, &mut reads);
            }
            for id in reads {
                state.active.remove(&id);
            }
            let baseline = state.clone();
            let mut branches = Vec::new();
            {
                let mut branch = baseline.clone();
                for s in &ie.then_body {
                    check_stmt(s, &mut branch, origins, file, diagnostics);
                }
                branches.push(branch);
            }
            for (_cond, body) in &ie.else_ifs {
                let mut branch = baseline.clone();
                for s in body {
                    check_stmt(s, &mut branch, origins, file, diagnostics);
                }
                branches.push(branch);
            }
            if let Some(body) = &ie.else_body {
                let mut branch = baseline.clone();
                for s in body {
                    check_stmt(s, &mut branch, origins, file, diagnostics);
                }
                branches.push(branch);
            } else {
                branches.push(baseline);
            }
            *state = join_states(branches);
        }
        Stmt::For(f) => {
            check_call_sites(&f.iterable, state, origins, file, diagnostics);
            check_oracle_prompts(&f.iterable, state, origins, file, diagnostics);
            let mut iterable_origins = HashSet::new();
            collect_value_origins(
                &f.iterable,
                state,
                origins.as_slice(),
                &mut iterable_origins,
            );
            state.bindings.insert(
                f.binding.node.clone(),
                BindingInfo {
                    origins: iterable_origins,
                    intact: None,
                },
            );
            let baseline = state.clone();
            let mut first = baseline.clone();
            let mut first_diagnostics = Vec::new();
            for s in &f.body {
                check_stmt(s, &mut first, origins, file, &mut first_diagnostics);
            }
            // The body may carry an alias into the next iteration, so walk it
            // again from the conservative join. Report only the second walk to
            // avoid duplicating diagnostics from the same spans.
            let joined = join_states(vec![baseline.clone(), first]);
            let mut second = joined;
            for s in &f.body {
                check_stmt(s, &mut second, origins, file, diagnostics);
            }
            *state = join_states(vec![baseline, second]);
        }
        Stmt::Spawn(spawn) => {
            if let Some(binding) = &spawn.binding {
                state
                    .bindings
                    .insert(binding.node.clone(), BindingInfo::default());
            }
            if let Some(alias) = &spawn.alias {
                check_spawn_expr_sinks(alias, state, origins, file, diagnostics);
            }
            for option in &spawn.options {
                match &option.node {
                    SpawnOption::KnowledgeFilter(expr) | SpawnOption::ConfidenceCap(expr) => {
                        check_spawn_expr_sinks(expr, state, origins, file, diagnostics);
                    }
                    SpawnOption::MemoryInit(_, expr) => {
                        check_spawn_expr_sinks(expr, state, origins, file, diagnostics);
                    }
                    SpawnOption::Isolate(_) => {}
                }
            }
        }
        Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
            // `say` is not a decision: it may print an unchecked value, but
            // arguments passed to a task/function call are still gated.
            check_call_sites(expr, state, origins, file, diagnostics);
            check_oracle_prompts(expr, state, origins, file, diagnostics);
        }
        // `transition` takes no value.
        _ => {}
    }
}

fn new_origin(origins: &mut Vec<Origin>, name: &str, kind: OriginKind) -> usize {
    let id = origins.len();
    origins.push(Origin {
        name: name.to_string(),
        kind,
    });
    id
}

/// Conservative join of branch states: an origin is cleared after the join
/// only when every path cleared it; a name is unchecked if any path made it
/// unchecked.
fn join_states(states: Vec<State>) -> State {
    let mut iter = states.into_iter();
    let Some(first) = iter.next() else {
        return State::default();
    };
    iter.fold(first, |a, b| join_two_states(&a, &b))
}

fn join_two_states(a: &State, b: &State) -> State {
    let active = a.active.union(&b.active).copied().collect();
    let mut names: HashSet<&String> = HashSet::new();
    names.extend(a.bindings.keys());
    names.extend(b.bindings.keys());
    let mut bindings = HashMap::new();
    for name in names {
        let ab = a.bindings.get(name);
        let bb = b.bindings.get(name);
        let mut origins = HashSet::new();
        if let Some(info) = ab {
            origins.extend(info.origins.iter().copied());
        }
        if let Some(info) = bb {
            origins.extend(info.origins.iter().copied());
        }
        let intact = match (
            ab.and_then(|info| info.intact),
            bb.and_then(|info| info.intact),
        ) {
            (Some(x), Some(y)) if x == y => Some(x),
            _ => None,
        };
        bindings.insert(name.clone(), BindingInfo { origins, intact });
    }
    State { bindings, active }
}

/// How a `command`/`exec` expression binds: `None` for anything else.
fn command_binding(expr: &Spanned<Expr>) -> Option<Binding> {
    match &expr.node {
        Expr::Command(c) if c.background.as_ref().is_some_and(|b| b.node) => {
            Some(Binding::BackgroundHandle)
        }
        Expr::Command(_) => Some(Binding::CommandRecord),
        Expr::Exec(_) => Some(Binding::Exec),
        Expr::Paren(inner) => command_binding(inner),
        _ => None,
    }
}

/// How a `command`/`exec` expression binds.
enum Binding {
    /// Foreground `command`: a record with `.success` / `.exit_code`.
    CommandRecord,
    /// `exec`: returns `Text`, so those fields do not exist.
    Exec,
    /// `command ... background true`: a handle inspected via `command.status`.
    BackgroundHandle,
}

/// True when the bound expression is a foreground `command` record, whose
/// `.success` / `.exit_code` fields are the deterministic gate. Shared with
/// `uncertain_checker` (#484). `exec` returns `Text` (#507) and a background
/// `command` returns a handle, so neither exposes those fields.
pub(super) fn is_command_record(expr: &Spanned<Expr>) -> bool {
    matches!(command_binding(expr), Some(Binding::CommandRecord))
}

// ── Expression walking ──────────────────────────────────────────

/// Base variable name of an access chain: `x.stdout` and `x` both give `x`.
fn base_name(expr: &Spanned<Expr>) -> Option<&str> {
    match &expr.node {
        Expr::Ident(n) => Some(n),
        Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) => base_name(inner),
        Expr::Paren(inner) => base_name(inner),
        _ => None,
    }
}

/// Collect the active unchecked origins whose values flow into `expr`.
/// Calls and oracle results are opaque (no callee summaries, and an oracle
/// verdict is a new value), but their arguments/prompts are checked separately.
fn collect_value_origins(
    expr: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    out: &mut HashSet<usize>,
) {
    match &expr.node {
        Expr::Ident(name) => {
            if let Some(info) = state.bindings.get(name) {
                for id in &info.origins {
                    if state.active.contains(id) && *id < origins.len() {
                        out.insert(*id);
                    }
                }
            }
        }
        Expr::FieldAccess(inner, _)
        | Expr::GlobAccess(inner)
        | Expr::Paren(inner)
        | Expr::UnaryOp(_, inner) => collect_value_origins(inner, state, origins, out),
        Expr::Template(parts) => {
            for part in parts {
                if let TemplatePart::Interp(e) | TemplatePart::RawInterp(e) = &part.node {
                    collect_value_origins(e, state, origins, out);
                }
            }
        }
        Expr::Constructor(c) => {
            for arg in &c.args {
                collect_value_origins(&arg.node.value, state, origins, out);
            }
        }
        Expr::ArrayLit(items) | Expr::FanOut(items) => {
            for item in items {
                collect_value_origins(item, state, origins, out);
            }
        }
        Expr::Compose(items) => {
            walk_compose_stages(items, state, origins, |item, stage_state| {
                collect_value_origins(item, stage_state, origins, out);
            });
        }
        Expr::Index(a, b) | Expr::BinOp(a, _, b) | Expr::TryOr(a, b) => {
            collect_value_origins(a, state, origins, out);
            collect_value_origins(b, state, origins, out);
        }
        Expr::MethodCall(recv, _, _) => collect_value_origins(recv, state, origins, out),
        // Calls, oracle calls, commands, sessions and literals carry no
        // command origin into their result.
        _ => {}
    }
}

/// The origin id when `expr` is the intact whole result or an alias of one.
fn intact_alias_origin(expr: &Spanned<Expr>, state: &State) -> Option<usize> {
    match &expr.node {
        Expr::Ident(name) => state
            .bindings
            .get(name)
            .and_then(|info| info.intact)
            .filter(|id| state.active.contains(id)),
        Expr::Paren(inner) => intact_alias_origin(inner, state),
        _ => None,
    }
}

fn clear_confidence_dispatch(subject: &str, state: &mut State) {
    let intact = state.bindings.get(subject).and_then(|info| info.intact);
    if let Some(id) = intact {
        state.active.remove(&id);
    }
}

/// Collect origins gated by a `.success` / `.exit_code` read on an intact
/// foreground command record (or an alias of the whole result).
fn collect_gate_origins(
    expr: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    out: &mut HashSet<usize>,
) {
    if let Expr::FieldAccess(inner, field) = &expr.node {
        if field.node == "success" || field.node == "exit_code" {
            if let Some(id) = intact_command_record_origin(inner, state, origins) {
                out.insert(id);
            }
        }
    }
    walk_children(expr, &mut |child| {
        collect_gate_origins(child, state, origins, out)
    });
}

fn intact_command_record_origin(
    expr: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
) -> Option<usize> {
    match &expr.node {
        Expr::Ident(name) => {
            let id = state.bindings.get(name)?.intact?;
            if state.active.contains(&id)
                && origins
                    .get(id)
                    .is_some_and(|origin| origin.kind == OriginKind::CommandRecord)
            {
                Some(id)
            } else {
                None
            }
        }
        Expr::Paren(inner) => intact_command_record_origin(inner, state, origins),
        _ => None,
    }
}

fn collect_expr_origins(expr: &Spanned<Expr>, state: &State, origins: &[Origin]) -> Vec<usize> {
    let mut set = HashSet::new();
    collect_value_origins(expr, state, origins, &mut set);
    let mut ids: Vec<usize> = set.into_iter().collect();
    ids.sort_unstable();
    ids
}

/// Walk a `>>` chain left to right, binding `_pipe` for each following stage
/// to the origins of the preceding stage's value.
fn walk_compose_stages(
    items: &[Spanned<Expr>],
    state: &State,
    origins: &[Origin],
    mut visit: impl FnMut(&Spanned<Expr>, &State),
) {
    let mut stage_state = state.clone();
    let mut left_origins: HashSet<usize> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            stage_state.bindings.insert(
                "_pipe".to_string(),
                BindingInfo {
                    origins: left_origins.clone(),
                    intact: None,
                },
            );
        }
        visit(item, &stage_state);
        let mut current = HashSet::new();
        collect_value_origins(item, &stage_state, origins, &mut current);
        left_origins = current;
    }
}

fn emit_sink_origins(
    value: &Spanned<Expr>,
    span: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for id in collect_expr_origins(value, state, origins) {
        emit_gate_error(&origins[id].name, span, file, diagnostics);
    }
}

/// An unchecked value passed as an argument to a task or function call is
/// E150 at the call site.
fn check_call_sites(
    expr: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let Expr::Compose(items) = &expr.node {
        walk_compose_stages(items, state, origins, |item, stage_state| {
            check_call_sites(item, stage_state, origins, file, diagnostics);
        });
        return;
    }
    match &expr.node {
        Expr::Call(c) => {
            for arg in &c.args {
                emit_sink_origins(&arg.node.value, expr, state, origins, file, diagnostics);
            }
        }
        Expr::MethodCall(_, _, args)
        | Expr::CommandMethod(_, args)
        | Expr::SessionMethod(_, args) => {
            for arg in args {
                emit_sink_origins(&arg.node.value, expr, state, origins, file, diagnostics);
            }
        }
        _ => {}
    }
    walk_children(expr, &mut |child| {
        check_call_sites(child, state, origins, file, diagnostics)
    });
}

/// Oracle prompts are sinks: an unchecked value may not reach `reason` or
/// `classify`.
fn check_oracle_prompts(
    expr: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let Expr::Compose(items) = &expr.node {
        walk_compose_stages(items, state, origins, |item, stage_state| {
            check_oracle_prompts(item, stage_state, origins, file, diagnostics);
        });
        return;
    }
    match &expr.node {
        Expr::Reason(r) => {
            emit_sink_origins(&r.prompt, expr, state, origins, file, diagnostics);
        }
        Expr::Classify(c) => {
            emit_sink_origins(&c.input, expr, state, origins, file, diagnostics);
        }
        _ => {}
    }
    walk_children(expr, &mut |child| {
        check_oracle_prompts(child, state, origins, file, diagnostics)
    });
}

fn check_spawn_expr_sinks(
    value: &Spanned<Expr>,
    state: &State,
    origins: &[Origin],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    check_call_sites(value, state, origins, file, diagnostics);
    check_oracle_prompts(value, state, origins, file, diagnostics);
    emit_sink_origins(value, value, state, origins, file, diagnostics);
}

/// Collect names of unchecked command records whose `.success` / `.exit_code`
/// is read. `records` holds only foreground `command` bindings, so a read on an
/// `exec` binding or a background handle is never treated as a gate (#507).
/// Shared with `uncertain_checker` (#484): the same read is a deterministic
/// verdict there, so it also satisfies the confidence gate.
pub(super) fn collect_gate_reads(
    expr: &Spanned<Expr>,
    records: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    if let Expr::FieldAccess(inner, field) = &expr.node {
        if field.node == "success" || field.node == "exit_code" {
            if let Some(name) = base_name(inner) {
                if records.contains(name) {
                    out.insert(name.to_string());
                }
            }
        }
    }
    walk_children(expr, &mut |child| collect_gate_reads(child, records, out));
}

fn walk_children(expr: &Spanned<Expr>, f: &mut impl FnMut(&Spanned<Expr>)) {
    match &expr.node {
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::Ident(_) | Expr::TypeAccess(_, _) => {}
        Expr::Template(parts) => {
            for p in parts {
                if let TemplatePart::Interp(e) | TemplatePart::RawInterp(e) = &p.node {
                    f(e);
                }
            }
        }
        Expr::Call(c) => {
            for a in &c.args {
                f(&a.node.value);
            }
        }
        Expr::Constructor(c) => {
            for a in &c.args {
                f(&a.node.value);
            }
        }
        Expr::Reason(r) => f(&r.prompt),
        Expr::Classify(c) => f(&c.input),
        Expr::Search(e)
        | Expr::Recall(e)
        | Expr::Exec(e)
        | Expr::Paren(e)
        | Expr::GlobAccess(e) => f(e),
        Expr::Command(c) => {
            f(&c.cmd);
            if let Some(wd) = &c.working_dir {
                f(wd);
            }
        }
        Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
            for a in args {
                f(&a.node.value);
            }
        }
        Expr::Session(_) | Expr::Find(_) => {}
        Expr::TryOr(a, b) => {
            f(a);
            f(b);
        }
        Expr::Compose(items) | Expr::FanOut(items) | Expr::ArrayLit(items) => {
            for it in items {
                f(it);
            }
        }
        Expr::FieldAccess(inner, _) => f(inner),
        Expr::Index(a, b) => {
            f(a);
            f(b);
        }
        Expr::MethodCall(recv, _, args) => {
            f(recv);
            for a in args {
                f(&a.node.value);
            }
        }
        Expr::BinOp(a, _, b) => {
            f(a);
            f(b);
        }
        Expr::UnaryOp(_, e) => f(e),
    }
}

// ── Diagnostics ─────────────────────────────────────────────────

fn emit_gate_error(
    name: &str,
    expr: &Spanned<Expr>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    diagnostics.push(
        Diagnostic::error(
            "E150",
            file,
            format!("command result `{name}` used before checking `{name}.success`"),
            expr.span.start..expr.span.end,
            "this decision may overrule a failed command",
        )
        .with_help(
            "branch on x.success (or x.exit_code) first; inside the failure branch an oracle may explain the failure, not decide it",
        ),
    );
}

// ── Tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn gate_errors(src: &str) -> Vec<String> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
            .into_iter()
            .filter(|d| d.code == "E150")
            .map(|d| d.message)
            .collect()
    }

    fn assert_flagged(src: &str) {
        let msgs = gate_errors(src);
        assert_eq!(msgs.len(), 1, "expected one E150, got: {msgs:?}");
        assert!(
            msgs[0].contains("used before checking"),
            "unexpected message: {}",
            msgs[0]
        );
    }

    fn assert_clean(src: &str) {
        let msgs = gate_errors(src);
        assert!(msgs.is_empty(), "unexpected E150: {msgs:?}");
    }

    #[test]
    fn give_of_unchecked_result_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command ["cargo", "test"]
    give x.stdout
"#,
        );
    }

    #[test]
    fn emit_of_unchecked_result_is_flagged() {
        assert_flagged(
            r#"
agent a
  on start
    x = command "cargo test"
    emit Done(out: x.stdout)
"#,
        );
    }

    #[test]
    fn oracle_prompt_of_unchecked_result_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    v = reason "judge {x.stdout}"
    when v.sure -> give v
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn exec_result_is_flagged_too() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = exec "cargo test"
    give x
"#,
        );
    }

    #[test]
    fn exec_exit_status_is_not_a_gate() {
        // `exec` returns Text: `x.exit_code` is a type error at runtime, so it
        // cannot be the deterministic gate (#507).
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = exec "cargo test"
    if x.exit_code != 0
      give "failed"
    else
      give x
"#,
        );
    }

    #[test]
    fn give_metadata_is_gated() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    give "ok" with detail: x.stdout
"#,
        );
    }

    #[test]
    fn when_dispatch_clears_exec() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = exec "cargo test"
    when x.sure -> give x
    else -> give "FAILED"
"#,
        );
    }

    #[test]
    fn memory_assignment_is_gated() {
        assert_flagged(
            r#"
agent a
  memory
    out: Text
  on start
    x = command "cargo test"
    memory.out = x.stdout
"#,
        );
    }

    #[test]
    fn memory_index_assignment_is_gated() {
        assert_flagged(
            r#"
agent a
  memory
    out: Text[]
  on start
    x = command "cargo test"
    memory.out[0] = x.stdout
"#,
        );
    }

    #[test]
    fn success_branch_clears_the_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    if x.success
      give x.stdout
    else
      give "tests failed"
"#,
        );
    }

    #[test]
    fn exit_code_branch_clears_the_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    if x.exit_code != 0
      give "tests failed"
    else
      give x.stdout
"#,
        );
    }

    #[test]
    fn gate_counts_after_the_if() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    if x.success
      say "green"
    give x.stdout
"#,
        );
    }

    #[test]
    fn oracle_in_failure_branch_is_allowed() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    if x.success
      give x.stdout
    else
      v = reason "explain this failure: {x.stderr}"
      when v.sure -> give v
      else -> give "unknown"
"#,
        );
    }

    #[test]
    fn background_command_is_exempt() {
        assert_clean(
            r#"
task t
  gives Text
  do
    h = command "cargo watch" background true
    say h.status
    give "started"
"#,
        );
    }

    #[test]
    fn say_of_unchecked_result_is_allowed() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    say x.stdout
    give "done"
"#,
        );
    }

    #[test]
    fn confidence_dispatch_clears_the_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    when x.sure -> give x.stdout
    else -> give "FAILED"
"#,
        );
    }

    #[test]
    fn match_on_exit_code_clears_the_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    match x.exit_code
      ok -> give x.stdout
      _ -> give "tests failed"
"#,
        );
    }

    #[test]
    fn alias_of_field_then_oracle_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    v = reason "judge {out}"
    when v.sure -> give v
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn alias_of_whole_result_then_oracle_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    r2 = x
    give r2.stdout
"#,
        );
    }

    #[test]
    fn alias_created_before_gate_used_after_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    if x.success
      say "green"
    give out
"#,
        );
    }

    #[test]
    fn gate_through_alias_of_whole_result_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    r2 = x
    out = x.stdout
    when r2.sure -> give out
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn template_bound_to_name_then_oracle_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    report = "result: {x.stdout}"
    v = reason "judge {report}"
    when v.sure -> give v
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn when_on_template_does_not_clear() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    report = "result: {x.stdout}"
    when report.sure -> give report
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn unchecked_call_argument_is_flagged() {
        assert_flagged(
            r#"
task relay
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    x = command "cargo test"
    relayed = relay(x.stdout)
    give relayed
"#,
        );
    }

    #[test]
    fn checked_call_argument_is_clean() {
        assert_clean(
            r#"
task relay
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    x = command "cargo test"
    if x.success
      say "ok"
    relayed = relay(x.stdout)
    give relayed
"#,
        );
    }

    #[test]
    fn say_of_alias_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    say out
    give "done"
"#,
        );
    }

    #[test]
    fn reassigning_alias_to_literal_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    out = "ok"
    give out
"#,
        );
    }

    #[test]
    fn reusing_variable_for_second_command_keeps_first_alias_unchecked() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    x = command "cargo build"
    if x.success
      say "ok"
    give out
"#,
        );
    }

    #[test]
    fn two_origins_one_checked_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    a = command "true"
    b = command "false"
    if a.success
      say "ok"
    give "{a.stdout} {b.stdout}"
"#,
        );
    }

    #[test]
    fn origin_cleared_in_one_branch_only_is_flagged_after_join() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    flag = true
    if flag
      if x.success
        say "ok"
    give x.stdout
"#,
        );
    }

    #[test]
    fn constructor_with_unchecked_field_then_give_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    report = Report(failures: x.stdout)
    give report
"#,
        );
    }

    #[test]
    fn list_with_unchecked_field_then_give_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    items = [x.stdout]
    give items
"#,
        );
    }

    #[test]
    fn parenthesised_command_then_alias_then_oracle_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    check = (command ["cargo", "test"])
    out = check.stdout
    v = reason "judge {out}"
    when v.sure -> give v
    else -> give "unknown"
"#,
        );
    }

    #[test]
    fn parenthesised_exec_then_alias_then_give_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    check = (exec "cargo test")
    out = check
    give out
"#,
        );
    }

    #[test]
    fn for_loop_over_unchecked_literal_binds_origin() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    check = command "cargo test"
    for line in [check.stdout]
      v = reason "line: {line}"
      when v.sure -> give v
      else -> give "unknown"
"#,
        );
    }

    #[test]
    fn for_loop_over_unchecked_collection_binds_origin() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    items = [x.stdout]
    for item in items
      give item
"#,
        );
    }

    #[test]
    fn for_loop_over_clean_list_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    items = ["a", "b"]
    for item in items
      give item
"#,
        );
    }

    #[test]
    fn loop_carried_alias_is_flagged_once() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    check = command ["false"]
    out = "clean"
    for i in [1, 2]
      verdict = reason "the check reported: {out}. ok?"
      out = check.stdout
      when verdict.sure -> give verdict
      else -> give "unknown"
"#,
        );
    }

    #[test]
    fn loop_body_gate_before_alias_use_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    check = command "cargo test"
    for i in [1, 2]
      out = check.stdout
      if check.success
        say "ok"
      give out
"#,
        );
    }

    #[test]
    fn pipe_to_task_argument_is_flagged() {
        assert_flagged(
            r#"
task relay
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    check = command "cargo test"
    check.stdout >> relay(_pipe)
    give "done"
"#,
        );
    }

    #[test]
    fn three_stage_pipe_to_task_argument_is_flagged() {
        assert_flagged(
            r#"
task relay
  needs text: Text
  gives Text
  do
    give text

task relay2
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    check = command "cargo test"
    check.stdout >> relay(_pipe) >> relay2(_pipe)
    give "done"
"#,
        );
    }

    #[test]
    fn checked_pipe_to_task_argument_is_clean() {
        assert_clean(
            r#"
task relay
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    check = command "cargo test"
    if check.success
      say "ok"
    check.stdout >> relay(_pipe)
    give "done"
"#,
        );
    }

    #[test]
    fn clean_pipe_example_is_clean() {
        assert_clean(
            r#"
task fetch_data
  needs source: Text
  gives Text
  do
    give source

task filter
  needs text: Text, status: Text
  gives Text
  do
    give text

task count
  needs text: Text
  gives Text
  do
    give text

task t
  gives Text
  do
    fetch_data("src") >> filter(_pipe, status: "active") >> count(_pipe)
    give "done"
"#,
        );
    }

    #[test]
    fn spawn_memory_init_with_unchecked_field_is_flagged() {
        assert_flagged(
            r#"
agent a
  on start
    check = command "cargo test"
    child = spawn specialist as "spec"
      with memory topic: check.stdout
"#,
        );
    }

    #[test]
    fn spawn_memory_init_with_checked_field_is_clean() {
        assert_clean(
            r#"
agent a
  on start
    check = command "cargo test"
    if check.success
      say "ok"
    child = spawn specialist as "spec"
      with memory topic: check.stdout
"#,
        );
    }

    #[test]
    fn plain_spawn_is_clean() {
        assert_clean(
            r#"
agent a
  on start
    child = spawn specialist as "spec"
      with memory topic: "topic"
"#,
        );
    }
}
