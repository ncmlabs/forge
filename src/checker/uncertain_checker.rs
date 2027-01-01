// FORGE uncertain checker — Principle I (Honesty) enforcement
// Detects oracle results (reason/classify/search) used without
// confidence dispatch (when/match). See issue #26.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::ast::ConfLevel;
use crate::ast::{Expr, Pattern, PoolStrategy, Program, Spanned, Stmt, TopLevel};
use crate::diagnostic::Diagnostic;

use super::{for_each_stmt_body, StatementBody};

// ── Public API ──────────────────────────────────────────────────

pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let pools = unknown_pools(program);
    let mut task_exits: HashMap<usize, State> = HashMap::new();
    let mut agent_exits: HashMap<usize, Vec<State>> = HashMap::new();

    for_each_stmt_body(program, |body| {
        let initial = State::with_pools(&pools);
        match body {
            // Pure functions can't use oracle ops (caught by pure_checker).
            StatementBody::Pure(_) | StatementBody::TaskIs(..) => {}
            StatementBody::Task(d, stmts) => {
                let exits = check_body_with_exits(stmts, &initial, file, &mut diagnostics);
                task_exits.insert(d as *const _ as usize, exits);
            }
            StatementBody::TaskIfFails(d, stmts) => {
                // The task body can fail anywhere, so names it left uncertain
                // are uncertain here too.
                let mut state = task_exits
                    .get(&(d as *const _ as usize))
                    .cloned()
                    .unwrap_or(initial);
                check_body(stmts, &mut state, file, &mut diagnostics, &mut Vec::new());
            }
            StatementBody::AgentHandler(agent, _) => {
                let exits = check_body_with_exits(body.stmts(), &initial, file, &mut diagnostics);
                let joined = agent_exits.entry(agent as *const _ as usize).or_default();
                joined.extend(std::iter::once(exits));
            }
            StatementBody::AgentStuck(agent, stmts) => {
                // `if stuck` runs in the handler's env, after the handler gave
                // or ended, so names the handler left uncertain stay uncertain.
                let handler_exits = agent_exits
                    .remove(&(agent as *const _ as usize))
                    .unwrap_or_default();
                let mut state = if handler_exits.is_empty() {
                    initial
                } else {
                    join_states(&handler_exits)
                };
                check_body(stmts, &mut state, file, &mut diagnostics, &mut Vec::new());
            }
            StatementBody::FlowStage(..)
            | StatementBody::Endpoint(_)
            | StatementBody::FnMain(_) => {
                let mut state = initial;
                check_body(
                    body.stmts(),
                    &mut state,
                    file,
                    &mut diagnostics,
                    &mut Vec::new(),
                );
            }
        }
    });

    diagnostics
}

/// Check a body and return its joined exit state: every `give` state plus the
/// normal end when the body can fall through. A handler's `if stuck` runs in
/// that env; a task's `if fails` sees the state its body can leave behind.
fn check_body_with_exits(
    stmts: &[Spanned<Stmt>],
    initial: &State,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> State {
    let mut state = initial.clone();
    let mut exits = Vec::new();
    if !check_body(stmts, &mut state, file, diagnostics, &mut exits) {
        exits.push(state);
    }
    if exits.is_empty() {
        initial.clone()
    } else {
        join_states(&exits)
    }
}

// ── Taint tracking ──────────────────────────────────────────────

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Flags {
    /// Participates in the E020 dispatch gate.
    tainted: bool,
    /// Confidence can be unknown (W020).
    unknown: bool,
}

impl Flags {
    fn union(self, other: Self) -> Self {
        Self {
            tainted: self.tainted || other.tainted,
            unknown: self.unknown || other.unknown,
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct State {
    // Groups of names known to hold the same value, with why the value is
    // uncertain. A name is in at most one group; a name in none is clean.
    groups: BTreeMap<BTreeSet<String>, Flags>,
    // #484: names last bound directly from a foreground `command` result.
    // Their `.success` / `.exit_code` field is a deterministic verdict, so
    // branching on it satisfies the confidence gate too (see IfElse/Match).
    command_bound: HashSet<String>,
    // Pools whose result can have unknown confidence.
    pools: BTreeSet<String>,
}

impl State {
    fn with_pools(pools: &BTreeSet<String>) -> Self {
        Self {
            pools: pools.clone(),
            ..Self::default()
        }
    }

    fn leave_group(&mut self, name: &str) {
        let Some(group) = self.group_of(name).cloned() else {
            return;
        };
        let Some(flags) = self.groups.remove(&group) else {
            return;
        };
        let mut rest = group;
        rest.remove(name);
        if !rest.is_empty() {
            self.groups.insert(rest, flags);
        }
    }

    fn bind_new(&mut self, name: &str, flags: Flags) {
        self.leave_group(name);
        self.groups.insert(BTreeSet::from([name.to_owned()]), flags);
    }

    fn alias(&mut self, name: &str, source: &str) {
        if name == source {
            return;
        }
        self.leave_group(name);
        let Some(mut group) = self.group_of(source).cloned() else {
            return;
        };
        let Some(flags) = self.groups.remove(&group) else {
            return;
        };
        group.insert(name.to_owned());
        self.groups.insert(group, flags);
    }

    /// Dispatch on `name` removes the whole group holding it.
    fn dispatch(&mut self, name: &str) {
        self.groups.retain(|group, _| !group.contains(name));
    }

    fn group_of(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.groups.keys().find(|group| group.contains(name))
    }

    fn flags_of(&self, name: &str) -> Option<Flags> {
        self.groups
            .iter()
            .find(|(group, _)| group.contains(name))
            .map(|(_, flags)| *flags)
    }

    fn is_tainted(&self, name: &str) -> bool {
        self.flags_of(name).is_some_and(|flags| flags.tainted)
    }

    fn can_be_unknown(&self, name: &str) -> bool {
        self.flags_of(name).is_some_and(|flags| flags.unknown)
    }
}

fn check_stmt(
    stmt: &Spanned<Stmt>,
    state: &mut State,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
    exits: &mut Vec<State>,
) -> bool {
    match &stmt.node {
        Stmt::Bind(name, expr) => {
            let name = name.node.as_str();
            if let Some(flags) = call_flags(expr, state) {
                state.bind_new(name, flags);
                // Only a foreground `command` record exposes `.success` /
                // `.exit_code`, so only it can be dispatched by reading them.
                if super::command_gate_checker::is_command_record(expr) {
                    state.command_bound.insert(name.to_owned());
                } else {
                    state.command_bound.remove(name);
                }
            } else if let Some(source) = plain_name(expr) {
                // Plain alias (also parenthesised): the new name holds the
                // same value, so it joins the source's group (or is clean).
                // Rebinding either name later changes only that name.
                // Aliases are not `command_bound`: `.success` / `.exit_code`
                // gates only work through the original direct binding.
                state.alias(name, source);
                state.command_bound.remove(name);
            } else {
                // Reassignment to non-oracle clears taint
                state.leave_group(name);
                state.command_bound.remove(name);
            }
            false
        }
        Stmt::Give(expr, _metas) => {
            // Inline oracle in give: always an error
            if expr_is_oracle(expr) {
                emit_inline_oracle_error(expr, file, diagnostics);
            } else if let Some(name) = expr_tainted_name(expr, state) {
                emit_unhandled_error(&name, expr, file, diagnostics);
            }
            exits.push(state.clone());
            true
        }
        Stmt::Say(_) | Stmt::ExprStmt(_) => {
            // say/expr of tainted value is fine — it's give that
            // promotes uncertain<T> to T.
            false
        }
        Stmt::When(when) => {
            // #814: a three-part chain on a model value with no `else`
            // matches nothing when the confidence is unknown.
            if when.else_body.is_none() {
                if let Some(subject) = three_part_subject(&when.clauses) {
                    if state.can_be_unknown(subject) {
                        emit_unknown_chain_warning(
                            subject,
                            stmt.span.start..stmt.span.end,
                            file,
                            diagnostics,
                        );
                    }
                }
            }
            // When dispatches on a confidence predicate — clear taint
            // for the subject variable and every alias of the same value.
            let mut running = state.clone();
            let mut continuations = Vec::new();
            for clause in &when.clauses {
                let subject = &clause.node.predicate.node.subject.node;
                running.dispatch(subject);
                let mut branch = running.clone();
                if !check_stmt(&clause.node.body, &mut branch, file, diagnostics, exits) {
                    continuations.push(branch);
                }
            }
            if let Some(else_clause) = &when.else_body {
                let mut branch = running.clone();
                if !check_stmt(
                    &else_clause.node.body,
                    &mut branch,
                    file,
                    diagnostics,
                    exits,
                ) {
                    continuations.push(branch);
                }
            } else {
                continuations.push(running);
            }
            if continuations.is_empty() {
                return true;
            }
            *state = join_states(&continuations);
            false
        }
        Stmt::Match(m) => {
            // Match on a tainted subject dispatches the uncertainty, and
            // `match r.exit_code` / `match r.success` on a direct foreground
            // `command` is the same deterministic gate as the IfElse arm.
            // Only the field itself counts, not a nested read.
            let mut base = state.clone();
            if let Some(name) = plain_name(&m.subject) {
                base.dispatch(name);
            } else if let Some(name) = match_gate_name(&m.subject, &base) {
                base.dispatch(name);
            }
            let mut continuations = Vec::new();
            let mut covered = false;
            for arm in &m.arms {
                if matches!(
                    &arm.node.pattern.node,
                    Pattern::Wildcard | Pattern::Binding(_)
                ) {
                    covered = true;
                }
                let mut branch = base.clone();
                if !check_stmt(&arm.node.body, &mut branch, file, diagnostics, exits) {
                    continuations.push(branch);
                }
            }
            if !covered {
                continuations.push(base);
            }
            if continuations.is_empty() {
                return true;
            }
            *state = join_states(&continuations);
            false
        }
        Stmt::IfElse(ie) => {
            // #484: `if x.success` / `if x.exit_code != 0` on a command result
            // is the deterministic verdict, so it also dispatches the
            // confidence uncertainty — no extra `when x.sure` gate is needed.
            let mut running = state.clone();
            let mut continuations = Vec::new();
            let gate_reads = |expr: &Spanned<Expr>, running: &mut State| {
                let mut reads = HashSet::new();
                super::command_gate_checker::collect_gate_reads(
                    expr,
                    &running.command_bound,
                    &mut reads,
                );
                for name in reads {
                    running.dispatch(&name);
                }
            };
            gate_reads(&ie.condition, &mut running);
            let mut branch = running.clone();
            if !check_body(&ie.then_body, &mut branch, file, diagnostics, exits) {
                continuations.push(branch);
            }
            for (cond, body) in &ie.else_ifs {
                gate_reads(cond, &mut running);
                let mut branch = running.clone();
                if !check_body(body, &mut branch, file, diagnostics, exits) {
                    continuations.push(branch);
                }
            }
            if let Some(body) = &ie.else_body {
                let mut branch = running.clone();
                if !check_body(body, &mut branch, file, diagnostics, exits) {
                    continuations.push(branch);
                }
            } else {
                continuations.push(running);
            }
            if continuations.is_empty() {
                return true;
            }
            *state = join_states(&continuations);
            false
        }
        Stmt::For(f) => {
            // Fixed point without diagnostics, then check the body once with
            // diagnostics from the stable head, which is the after-loop state.
            // A loop may run zero times.
            // shortcut: nested loops are solved again on every outer pass, slow for
            // dozens of names shifted through two loops; cache per loop as in
            // `command_gate_checker` if a real program needs it.
            let binding = f.binding.node.as_str();
            let iterable = strip_parens(&f.iterable);
            let binding_flags = expression_flags(iterable, state);
            // Hide any outer name the loop binding shadows under a unique name
            // no source can spell, so the outer value still joins, dispatches
            // and splits normally while the body sees the loop variable.
            let hidden = format!("{binding}\0{}", stmt.span.start);
            rename_name(state, binding, &hidden);
            let pre_loop = state.clone();
            let mut head = pre_loop.clone();
            loop {
                let mut iteration = head.clone();
                set_loop_binding(&mut iteration, binding, binding_flags);
                let leaves = check_body(
                    &f.body,
                    &mut iteration,
                    "",
                    &mut Vec::new(),
                    &mut Vec::new(),
                );
                let next_head = if leaves {
                    pre_loop.clone()
                } else {
                    join_states(&[pre_loop.clone(), iteration])
                };
                if next_head == head {
                    break;
                }
                head = next_head;
            }
            let mut iteration = head.clone();
            set_loop_binding(&mut iteration, binding, binding_flags);
            check_body(&f.body, &mut iteration, file, diagnostics, exits);
            set_loop_binding(&mut head, binding, None);
            rename_name(&mut head, &hidden, binding);
            *state = head;
            false
        }
        // Other statements don't interact with taint tracking
        _ => false,
    }
}

fn check_body(
    stmts: &[Spanned<Stmt>],
    state: &mut State,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
    exits: &mut Vec<State>,
) -> bool {
    for stmt in stmts {
        if check_stmt(stmt, state, file, diagnostics, exits) {
            return true;
        }
    }
    false
}

/// Join continuations: a name is uncertain if uncertain on any path. Two names
/// stay in one group only if on every path they are in the same group or both
/// clean; flags are joined over the paths where the group exists. For a name
/// tainted on any path only its tainted groups count, so a skill or pool value
/// on one path cannot split names that one dispatch covers.
/// `command_bound` is bound on every path.
fn join_states(states: &[State]) -> State {
    assert!(
        !states.is_empty(),
        "join_states requires at least one state"
    );

    let names: BTreeSet<String> = states
        .iter()
        .flat_map(|state| state.groups.keys().flatten().cloned())
        .collect();
    type GroupJoin<'a> = BTreeMap<Vec<Option<&'a BTreeSet<String>>>, (BTreeSet<String>, Flags)>;
    let mut by_signature: GroupJoin<'_> = BTreeMap::new();
    for name in names {
        let tainted = states.iter().any(|state| state.is_tainted(&name));
        let signature = states
            .iter()
            .map(|state| {
                state
                    .group_of(&name)
                    .filter(|_| !tainted || state.is_tainted(&name))
            })
            .collect();
        let flags = states
            .iter()
            .filter_map(|state| state.flags_of(&name))
            .fold(Flags::default(), |acc, flags| acc.union(flags));
        let entry = by_signature
            .entry(signature)
            .or_insert_with(|| (BTreeSet::new(), Flags::default()));
        entry.0.insert(name);
        entry.1 = entry.1.union(flags);
    }

    let mut command_bound = states[0].command_bound.clone();
    for state in &states[1..] {
        command_bound.retain(|name| state.command_bound.contains(name));
    }
    State {
        groups: by_signature.into_values().collect(),
        command_bound,
        pools: states[0].pools.clone(),
    }
}

fn strip_parens(mut expr: &Spanned<Expr>) -> &Spanned<Expr> {
    while let Expr::Paren(inner) = &expr.node {
        expr = inner;
    }
    expr
}

/// Set the `for` binding at the start of an iteration: uncertain on its own
/// when the iterable is uncertain, clean otherwise, and never command-bound.
fn set_loop_binding(state: &mut State, name: &str, flags: Option<Flags>) {
    match flags {
        Some(flags) => state.bind_new(name, flags),
        None => state.leave_group(name),
    }
    state.command_bound.remove(name);
}

/// Move a name in the taint groups and `command_bound`, keeping its group link.
fn rename_name(state: &mut State, from: &str, to: &str) {
    if let Some(mut group) = state.group_of(from).cloned() {
        let Some(flags) = state.groups.remove(&group) else {
            return;
        };
        group.remove(from);
        group.insert(to.to_owned());
        state.groups.insert(group, flags);
    }
    if state.command_bound.remove(from) {
        state.command_bound.insert(to.to_owned());
    }
}

/// The name bound by a plain (possibly parenthesised) identifier, if any.
fn plain_name(expr: &Spanned<Expr>) -> Option<&str> {
    match &strip_parens(expr).node {
        Expr::Ident(name) => Some(name),
        _ => None,
    }
}

/// The command-bound name gated by `match r.success` / `match r.exit_code`
/// (also parenthesised). A read nested inside another expression is not a gate.
fn match_gate_name<'a>(expr: &'a Spanned<Expr>, state: &State) -> Option<&'a str> {
    let Expr::FieldAccess(base, field) = &strip_parens(expr).node else {
        return None;
    };
    if field.node != "success" && field.node != "exit_code" {
        return None;
    }
    let Expr::Ident(name) = &strip_parens(base).node else {
        return None;
    };
    state.command_bound.contains(name).then_some(name.as_str())
}

// ── Oracle detection ────────────────────────────────────────────

/// Returns true if the expression is directly an oracle call
/// (reason, classify, search).
fn expr_is_oracle(expr: &Spanned<Expr>) -> bool {
    matches!(
        &expr.node,
        Expr::Reason(_)
            | Expr::Classify(_)
            | Expr::Search(_)
            | Expr::Recall(_)
            | Expr::Exec(_)
            | Expr::Command(_)
            | Expr::Session(_)
            | Expr::CommandMethod(_, _)
            | Expr::SessionMethod(_, _)
    ) || expr
        .node
        .knowledge_call()
        .is_some_and(|(spec, _)| spec.oracle)
}

/// Oracle calls whose confidence can be unknown (#814, #849).
fn oracle_may_be_unknown(expr: &Spanned<Expr>) -> bool {
    match &expr.node {
        Expr::Reason(_) | Expr::Classify(_) | Expr::Recall(_) => true,
        _ => expr
            .node
            .knowledge_call()
            .is_some_and(|(spec, _)| spec.oracle),
    }
}

/// Pools whose result can have unknown confidence: `fastest`, `all` and
/// `first` pass worker confidence through, and a fallback may return unknown;
/// `majority` and `quorum` always return consensus confidence.
fn unknown_pools(program: &Program) -> BTreeSet<String> {
    program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Pool(pool)
                if pool.fallback.is_some()
                    || matches!(
                        pool.strategy.node,
                        PoolStrategy::Fastest | PoolStrategy::All | PoolStrategy::First(_)
                    ) =>
            {
                Some(pool.name.node.clone())
            }
            _ => None,
        })
        .collect()
}

/// A call that starts a new uncertain group: an oracle, a skill call or an
/// unknown-capable pool call.
fn call_flags(expr: &Spanned<Expr>, state: &State) -> Option<Flags> {
    if expr_is_oracle(expr) {
        Some(Flags {
            tainted: true,
            unknown: oracle_may_be_unknown(expr),
        })
    } else if expr_is_skill_call(expr) || expr_is_unknown_pool_call(expr, state) {
        Some(Flags {
            tainted: false,
            unknown: true,
        })
    } else {
        None
    }
}

/// Flags an expression carries when its value is bound to a fresh name (a
/// `for` binding), including a value reached through field or index access.
fn expression_flags(expr: &Spanned<Expr>, state: &State) -> Option<Flags> {
    if let Some(flags) = call_flags(expr, state) {
        return Some(flags);
    }
    if let Some(name) = expr_tainted_name(expr, state) {
        return state.flags_of(&name);
    }
    plain_name(expr).and_then(|name| state.flags_of(name))
}

/// `pool.send(...)` or `pool(...)` for a pool whose result can be unknown.
fn expr_is_unknown_pool_call(expr: &Spanned<Expr>, state: &State) -> bool {
    match &strip_parens(expr).node {
        Expr::MethodCall(receiver, method, _) if method.node == "send" => {
            matches!(&receiver.node, Expr::Ident(name) if state.pools.contains(name))
        }
        Expr::Call(call) => state.pools.contains(&call.name.node),
        _ => false,
    }
}

/// If the expression references a tainted variable (directly, via field/glob
/// access, or by indexing a list), return that variable's name.
fn expr_tainted_name(expr: &Spanned<Expr>, state: &State) -> Option<String> {
    match &expr.node {
        Expr::Paren(inner) => expr_tainted_name(inner, state),
        Expr::Ident(name) => {
            if state.is_tainted(name) {
                Some(name.clone())
            } else {
                None
            }
        }
        Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) | Expr::Index(inner, _) => {
            expr_tainted_name(inner, state)
        }
        _ => None,
    }
}

// ── Diagnostics ─────────────────────────────────────────────────

fn emit_unhandled_error(
    name: &str,
    expr: &Spanned<Expr>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    diagnostics.push(
        Diagnostic::error(
            "E020",
            file,
            format!(
                "unhandled uncertain: `{}` may be uncertain and must be dispatched with when/match",
                name
            ),
            expr.span.start..expr.span.end,
            "this value came from an oracle call",
        )
        .with_help("use `when result.sure -> ...` or `match result` to handle uncertainty first"),
    );
}

fn emit_inline_oracle_error(expr: &Spanned<Expr>, file: &str, diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.push(
        Diagnostic::error(
            "E021",
            file,
            "unhandled uncertain: oracle result given without confidence dispatch".to_string(),
            expr.span.start..expr.span.end,
            "this oracle call returns uncertain<T> which cannot be given directly",
        )
        .with_help("bind the result to a variable, then use `when` or `match` before giving"),
    );
}

/// The common subject of a chain covering `sure`, `unsure` and `unreliable`,
/// if every clause is on that one value.
fn three_part_subject(clauses: &[Spanned<crate::ast::WhenClause>]) -> Option<&str> {
    let mut subject: Option<&str> = None;
    let mut levels = BTreeSet::new();
    for clause in clauses {
        let name = clause.node.predicate.node.subject.node.as_str();
        if subject.is_none() {
            subject = Some(name);
        } else if subject != Some(name) {
            return None;
        }
        levels.insert(level_name(&clause.node.predicate.node.level.node));
    }
    if levels.contains("sure") && levels.contains("unsure") && levels.contains("unreliable") {
        subject
    } else {
        None
    }
}

fn level_name(level: &ConfLevel) -> &'static str {
    match level {
        ConfLevel::Sure(_) => "sure",
        ConfLevel::Unsure => "unsure",
        ConfLevel::Unreliable => "unreliable",
        ConfLevel::Conflicted => "conflicted",
    }
}

/// A `skill.*` call: `skill.<ns>.<method>(...)` or `skill.<method>(...)`.
fn expr_is_skill_call(expr: &Spanned<Expr>) -> bool {
    let Expr::MethodCall(receiver, _, _) = &strip_parens(expr).node else {
        return false;
    };
    dotted_name(&receiver.node).is_some_and(|path| path == "skill" || path.starts_with("skill."))
}

fn dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(name) => Some(name.clone()),
        Expr::FieldAccess(inner, field) => {
            Some(format!("{}.{}", dotted_name(&inner.node)?, field.node))
        }
        Expr::Paren(inner) => dotted_name(&inner.node),
        _ => None,
    }
}

fn emit_unknown_chain_warning(
    name: &str,
    span: std::ops::Range<usize>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    diagnostics.push(
        Diagnostic::warning(
            "W020",
            file,
            format!(
                "when chain on `{name}` covers sure, unsure and unreliable but has no else: when the confidence is unknown, no clause matches and nothing runs"
            ),
            span,
            "this value can come from a model, whose confidence can be unknown",
        )
        .with_help("add an else branch for the case where the confidence is unknown"),
    );
}

// ── Tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn uncertain_errors(src: &str) -> Vec<String> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
            .into_iter()
            .filter(|d| d.code == "E020")
            .map(|d| d.message)
            .collect()
    }

    fn diags(src: &str) -> Vec<Diagnostic> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
    }

    fn w020_warnings(src: &str) -> Vec<Diagnostic> {
        diags(src)
            .into_iter()
            .filter(|d| d.code == "W020")
            .collect()
    }

    fn assert_one_w020(src: &str) {
        let warns = w020_warnings(src);
        assert_eq!(warns.len(), 1, "expected one W020, got: {warns:?}");
        assert!(warns[0].message.contains("unknown"), "{warns:?}");
        assert!(warns[0].message.contains("no else"), "{warns:?}");
        assert!(
            warns[0].help.as_deref().unwrap_or("").contains("else"),
            "{warns:?}"
        );
    }

    fn body_program(kind: &str, body: &str) -> String {
        let pad = if kind == "endpoint" { "  " } else { "    " };
        let indented = body
            .lines()
            .map(|line| format!("{pad}{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        match kind {
            "endpoint" => format!("endpoint e(q: Text) -> Text\n{indented}\n"),
            "if_fails" => {
                format!("task t\n  needs q: Text\n  gives Text\n  do\n    say q\n  if fails\n{indented}\n")
            }
            "if_stuck" => {
                format!("agent a\n  on start\n    say \"ok\"\n  if stuck for 3 turns\n{indented}\n")
            }
            other => panic!("unknown body kind {other}"),
        }
    }

    fn assert_alias_refused_before_dispatch() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    give b
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "give b before dispatch must be refused: {msgs:?}"
        );
    }

    #[test]
    fn exit_status_branch_dispatches_command_uncertainty() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    result = command ["cargo", "test"] timeout 10m
    if result.success
      give result.stdout
    else
      give result.stderr
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn exec_exit_status_branch_is_not_a_gate() {
        // `exec` returns Text: `result.exit_code` cannot dispatch it (#507).
        // The E150 twin of this case lives in `command_gate_checker`.
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    result = exec "cargo test"
    if result.exit_code != 0
      give "failed"
    else
      give result
"#,
        );
        assert_eq!(msgs.len(), 1, "exec has no exit_code field: {msgs:?}");
    }

    #[test]
    fn when_dispatch_clears_exec_uncertainty() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    result = exec "cargo test"
    when result.sure -> give result
    else -> give "FAILED"
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn oracle_result_still_needs_its_own_gate() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    if x.success
      v = reason "explain"
      give v
"#,
        );
        assert_eq!(msgs.len(), 1, "reason still needs when/match: {msgs:?}");
    }

    #[test]
    fn alias_of_command_then_reason_needs_uncertainty_dispatch() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = command "x"
    b = a
    a = reason "why"
    when b.sure -> give a
    else -> give "no"
"#,
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("E020") || m.contains("uncertain")),
            "expected E020, got: {msgs:?}"
        );
    }

    #[test]
    fn recall_inline_give_is_e021() {
        let ds = diags("task t\n  gives Text\n  do\n    give recall \"q\"\n");
        assert!(ds.iter().any(|d| d.code == "E021"), "{ds:?}");
    }

    #[test]
    fn knowledge_query_inline_give_is_e021() {
        let ds = diags(
            "task t\n  gives Text\n  do\n    give knowledge.query(query: \"q\", max_tokens: 10)\n",
        );
        assert!(ds.iter().any(|d| d.code == "E021"), "{ds:?}");
    }

    #[test]
    fn knowledge_list_and_open_inline_give_are_e021() {
        for src in [
            "task t\n  gives Text\n  do\n    give knowledge.list(query: \"q\", limit: 5)\n",
            "task t\n  gives Text\n  do\n    give knowledge.open(id: \"x\", max_tokens: 10)\n",
        ] {
            let ds = diags(src);
            assert!(ds.iter().any(|d| d.code == "E021"), "{src}: {ds:?}");
        }
    }

    #[test]
    fn knowledge_supersede_is_effect_not_oracle_and_needs_no_dispatch() {
        for src in [
            "task t\n  gives Text\n  do\n    give knowledge.supersede(id: \"x\", content: \"y\")\n",
            "task t\n  gives Text\n  do\n    r = knowledge.supersede(id: \"x\", content: \"y\")\n    give r\n",
        ] {
            let ds = diags(src);
            assert!(
                ds.is_empty(),
                "knowledge.supersede is an effect, not an oracle: {src}: {ds:?}"
            );
        }
    }

    #[test]
    fn recall_result_needs_dispatch_after_binding() {
        let msgs =
            uncertain_errors("task t\n  gives Text\n  do\n    r = recall \"q\"\n    give r\n");
        assert_eq!(msgs.len(), 1, "{msgs:?}");
    }

    #[test]
    fn knowledge_query_result_needs_dispatch_after_binding() {
        let msgs = uncertain_errors(
            "task t\n  gives Text\n  do\n    r = knowledge.query(query: \"q\", max_tokens: 10)\n    give r\n",
        );
        assert_eq!(msgs.len(), 1, "{msgs:?}");
    }

    #[test]
    fn recall_dispatch_clears_uncertainty() {
        let msgs = uncertain_errors(
            "task t\n  gives Text\n  do\n    r = recall \"q\"\n    when r.sure -> give r\n    else -> give \"\"\n",
        );
        assert!(msgs.is_empty(), "{msgs:?}");
    }

    #[test]
    fn knowledge_query_dispatch_clears_uncertainty() {
        let msgs = uncertain_errors(
            "task t\n  gives Text\n  do\n    r = knowledge.query(query: \"q\", max_tokens: 10)\n    when r.sure -> give r\n    else -> give \"\"\n",
        );
        assert!(msgs.is_empty(), "{msgs:?}");
    }

    #[test]
    fn knowledge_list_and_open_results_need_dispatch_and_clear_it() {
        let needs_dispatch = [
            "task t\n  gives Text\n  do\n    r = knowledge.list(query: \"q\", limit: 5)\n    give r\n",
            "task t\n  gives Text\n  do\n    r = knowledge.open(id: \"x\", max_tokens: 10)\n    give r\n",
        ];
        for src in needs_dispatch {
            let msgs = uncertain_errors(src);
            assert_eq!(msgs.len(), 1, "{src}: {msgs:?}");
        }
        let dispatched = [
            "task t\n  gives Text\n  do\n    r = knowledge.list(query: \"q\", limit: 5)\n    when r.sure -> give \"{r}\"\n    else -> give \"\"\n",
            "task t\n  gives Text\n  do\n    r = knowledge.open(id: \"x\", max_tokens: 10)\n    when r.sure -> give r\n    else -> give \"\"\n",
        ];
        for src in dispatched {
            let msgs = uncertain_errors(src);
            assert!(msgs.is_empty(), "{src}: {msgs:?}");
        }
    }

    #[test]
    fn knowledge_list_loop_open_requires_dispatch() {
        let clean = uncertain_errors(
            r#"
task t
  gives Text
  do
    found = knowledge.list(query: "q", limit: 5)
    say "count: {found.length}"
    for ref in found
      entry = knowledge.open(id: ref.id, max_tokens: 10)
      when entry.sure -> say entry
      else -> say "no"
    give "done"
"#,
        );
        assert!(clean.is_empty(), "{clean:?}");

        let tainted = uncertain_errors(
            r#"
task t
  gives Text
  do
    found = knowledge.list(query: "q", limit: 5)
    for ref in found
      entry = knowledge.open(id: ref.id, max_tokens: 10)
      give entry
    give "done"
"#,
        );
        assert_eq!(tainted.len(), 1, "{tainted:?}");
        assert!(tainted[0].contains("`entry`"), "{tainted:?}");
    }

    #[test]
    fn recall_query_gate_read_clears_command_taint() {
        // The condition walks into the recall query template through
        // command_gate_checker::walk_children.
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = command "false"
    if recall "{x.success}" == "true"
      give x.stdout
    else
      give "no"
"#,
        );
        assert!(msgs.is_empty(), "{msgs:?}");
    }

    #[test]
    fn knowledge_query_gate_read_clears_command_taint() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = command "false"
    if knowledge.query(query: "{x.success}", max_tokens: 10) == "true"
      give x.stdout
    else
      give "no"
"#,
        );
        assert!(msgs.is_empty(), "{msgs:?}");
    }

    #[test]
    fn match_exit_code_dispatches_command_uncertainty() {
        let msgs = uncertain_errors(
            r#"
task probe
  gives Text
  do
    r = command ["true"]
    match r.exit_code
      _ -> give r.stdout

fn main
  say probe()
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn plain_alias_of_oracle_result_is_tainted() {
        let msgs = uncertain_errors(
            r#"
task probe
  gives Text
  do
    a = reason "hello"
    b = a
    give b
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "alias of oracle result must be tainted: {msgs:?}"
        );
    }

    #[test]
    fn give_command_stdout_before_any_dispatch_is_e020_and_e150() {
        let src = r#"
task probe
  gives Text
  do
    r = command ["true"]
    give r.stdout
"#;
        assert_eq!(uncertain_errors(src).len(), 1, "expected one E020");
        let program = parse(src).expect("parse failed");
        let gate = crate::checker::command_gate_checker::check(&program, "test.forge");
        assert!(
            gate.iter().any(|d| d.code == "E150"),
            "expected E150 from command_gate_checker: {gate:?}"
        );
    }

    #[test]
    fn when_on_one_alias_clears_the_other_alias() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    when a.sure -> give b
    else -> give "no"
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn when_on_alias_clears_original() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    when b.sure -> give a
    else -> give "no"
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn alias_chain_propagates_taint() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    c = b
    give c
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "chain of aliases must stay tainted: {msgs:?}"
        );
    }

    #[test]
    fn rebinding_source_to_literal_leaves_alias_tainted() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    a = "text"
    give b
"#,
        );
        assert_eq!(msgs.len(), 1, "rebinding a must not clear b: {msgs:?}");
    }

    #[test]
    fn rebinding_source_to_literal_clears_only_that_name() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    a = "text"
    give a
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn rebinding_alias_to_literal_is_clean() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    b = "text"
    give b
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn match_on_exec_exit_code_is_not_a_gate() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    result = exec "cargo test"
    match result.exit_code
      _ -> give result
"#,
        );
        assert_eq!(msgs.len(), 1, "exec has no exit_code gate: {msgs:?}");
    }

    #[test]
    fn alias_of_command_cleared_by_gate_on_original() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = command ["true"]
    b = r
    if r.success
      give b.stdout
    else
      give "no"
"#,
        );
        assert!(msgs.is_empty(), "unexpected E020: {msgs:?}");
    }

    #[test]
    fn parenthesised_alias_of_oracle_result_is_tainted() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = (a)
    give b
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "parenthesised alias must be tainted: {msgs:?}"
        );
    }

    #[test]
    fn field_template_and_call_bindings_of_oracle_result_stay_untainted() {
        let field = uncertain_errors(
            "task t\n  gives Text\n  do\n    a = reason \"x\"\n    out = a.stdout\n    give out\n",
        );
        assert!(
            field.is_empty(),
            "field binding must stay untainted: {field:?}"
        );
        let template = uncertain_errors(
            "task t\n  gives Text\n  do\n    a = reason \"x\"\n    b = \"{a}\"\n    give b\n",
        );
        assert!(
            template.is_empty(),
            "template binding must stay untainted: {template:?}"
        );
        let call = uncertain_errors(
            "task t\n  gives Text\n  do\n    a = reason \"x\"\n    b = relay(a)\n    give b\n",
        );
        assert!(
            call.is_empty(),
            "call binding must stay untainted: {call:?}"
        );
    }

    #[test]
    fn alias_in_then_does_not_leak_into_else() {
        assert_alias_refused_before_dispatch();
        let clean_else = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    if true
      b = a
    else
      b = "clean"
      give b
    give "done"
"#,
        );
        assert!(
            clean_else.is_empty(),
            "then alias leaked into else: {clean_else:?}"
        );

        let swapped = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    if true
      b = "clean"
      give b
    else
      b = a
    give "done"
"#,
        );
        assert!(
            swapped.is_empty(),
            "swapped bodies must be clean: {swapped:?}"
        );

        let existing_clean = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = "clean"
    if true
      b = a
    else
      give b
    give "done"
"#,
        );
        assert!(
            existing_clean.is_empty(),
            "then alias must not taint sibling's existing clean value: {existing_clean:?}"
        );
    }

    #[test]
    fn dispatch_of_alias_inside_if_does_not_clear_sibling_path() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    if true
      when b.sure -> say "sure"
    give a
"#,
        );
        assert_eq!(msgs.len(), 1, "give a must still be tainted: {msgs:?}");
    }

    #[test]
    fn both_branches_rebinding_clear_taint_but_one_does_not() {
        let clean = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    if true
      a = "text"
    else
      a = "text"
    give a
"#,
        );
        assert!(clean.is_empty(), "unexpected E020: {clean:?}");

        let tainted = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    if true
      a = "text"
    else
      say "keep"
    give a
"#,
        );
        assert_eq!(
            tainted.len(),
            1,
            "one tainted branch must keep a tainted: {tainted:?}"
        );
    }

    #[test]
    fn if_body_ending_in_give_does_not_taint_what_follows() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = "clean"
    if true
      a = reason "x"
      give "early"
    give a
"#,
        );
        assert!(
            msgs.is_empty(),
            "leaving branch must not contribute to the join: {msgs:?}"
        );
    }

    #[test]
    fn for_body_rebinding_joins_with_before_state() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    for item in [1]
      a = "text"
    give a
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "zero-iteration path keeps a tainted: {msgs:?}"
        );
    }

    #[test]
    fn match_on_template_containing_success_is_not_a_gate() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = command ["true"]
    match reason "check {r.success}"
      _ -> give r.stdout
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "nested success read must not gate match: {msgs:?}"
        );
    }

    #[test]
    fn if_success_on_alias_is_not_a_gate() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = command ["true"]
    b = r
    if b.success
      say "ok"
    give r.stdout
"#,
        );
        assert_eq!(msgs.len(), 1, "alias must not carry command gate: {msgs:?}");
    }

    #[test]
    fn nested_if_that_always_gives_preserves_command_bound() {
        let msgs = uncertain_errors(
            r#"
task t
  needs a: Bool, b: Bool
  gives Text
  do
    r = command ["true"]
    if a
      if b
        give "one"
      else
        give "two"
    if r.success
      give r.stdout
    else
      give "failed"

fn main
  say t(false, false)
"#,
        );
        assert!(
            msgs.is_empty(),
            "nested all-give if must not drop command_bound: {msgs:?}"
        );
    }

    #[test]
    fn nested_when_and_match_that_always_give_preserve_command_bound() {
        let when_msgs = uncertain_errors(
            r#"
task t
  needs a: Bool
  gives Text
  do
    r = command ["true"]
    w = reason "x"
    if a
      when w.sure -> give "one"
      else -> give "two"
    if r.success
      give r.stdout
    else
      give "failed"
"#,
        );
        assert!(
            when_msgs.is_empty(),
            "nested all-give when must not drop command_bound: {when_msgs:?}"
        );

        let match_msgs = uncertain_errors(
            r#"
task t
  needs a: Bool
  gives Text
  do
    r = command ["true"]
    if a
      match r.exit_code
        _ -> give "one"
    if r.success
      give r.stdout
    else
      give "failed"
"#,
        );
        assert!(
            match_msgs.is_empty(),
            "nested all-give match must not drop command_bound: {match_msgs:?}"
        );
    }

    #[test]
    fn inner_if_without_else_still_continues_after_a_give_body() {
        let msgs = uncertain_errors(
            r#"
task t
  needs a: Bool, b: Bool
  gives Text
  do
    src = reason "x"
    if a
      if b
        give "early"
      out = src
    give out
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "outer body must still taint out after inner non-leaving if: {msgs:?}"
        );
        assert!(
            msgs[0].contains("`out`"),
            "expected E020 on out, got: {msgs:?}"
        );
    }

    #[test]
    fn different_values_per_path_are_not_one_alias_group() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = reason "x"
    y = reason "y"
    if true
      a = x
    else
      a = y
    when a.sure -> give x
    else -> give "no"

fn main
  say t()
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "a is not the same value as x on every path: {msgs:?}"
        );
        assert!(msgs[0].contains("`x`"), "expected E020 on x: {msgs:?}");
    }

    #[test]
    fn loop_rebind_does_not_keep_aliases_together() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task loop_alias
  gives Text
  do
    x = reason "first"
    y = reason "second"
    a = x
    b = x
    for item in [1, 2]
      a = b
      b = y
    when a.sure -> give x
    else -> give "no"
"#,
        );
        assert_eq!(msgs.len(), 1, "loop rebind separates a from x: {msgs:?}");
        assert!(msgs[0].contains("`x`"), "expected E020 on x: {msgs:?}");
    }

    #[test]
    fn loop_previous_pass_value_is_not_same_alias_group() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task previous_result
  gives Text
  do
    current = "seed"
    previous = "seed"
    for item in [1, 2]
      previous = current
      current = reason "new result"
    when current.sure -> give previous
    else -> give "no"
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "previous holds the prior pass, not the final value: {msgs:?}"
        );
        assert!(
            msgs[0].contains("`previous`"),
            "expected E020 on previous: {msgs:?}"
        );
    }

    #[test]
    fn later_when_clause_does_not_clear_for_earlier_body() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task mixed_subjects
  gives Text
  do
    x = reason "first"
    y = reason "second"
    a = x
    when y.sure -> give x
    when a.sure -> give "handled"
    else -> give "no"
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "later clause must not clear an earlier body: {msgs:?}"
        );
        assert!(msgs[0].contains("`x`"), "expected E020 on x: {msgs:?}");
    }

    #[test]
    fn nested_alias_join_refuses_give_x() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task nested
  needs c: Bool, d: Bool
  gives Text
  do
    x = reason "first"
    y = reason "second"
    a = x
    b = x
    if c
      if d
        a = y
        b = y
      else
        say "keep"
    else
      say "keep"
    when a.sure -> give x
    else -> give "no"
"#,
        );
        assert_eq!(msgs.len(), 1, "a is only sometimes x: {msgs:?}");
        assert!(msgs[0].contains("`x`"), "expected E020 on x: {msgs:?}");
    }

    #[test]
    fn nested_alias_join_accepts_give_b() {
        assert_alias_refused_before_dispatch();
        let msgs = uncertain_errors(
            r#"
task nested
  needs c: Bool, d: Bool
  gives Text
  do
    x = reason "first"
    y = reason "second"
    a = x
    b = x
    if c
      if d
        a = y
        b = y
      else
        say "keep"
    else
      say "keep"
    when a.sure -> give b
    else -> give "no"
"#,
        );
        assert!(
            msgs.is_empty(),
            "a and b are the same value on every path: {msgs:?}"
        );
    }

    #[test]
    fn dispatch_only_inside_if_does_not_clear_after_it() {
        let msgs = uncertain_errors(
            r#"
task t
  needs c: Bool
  gives Text
  do
    x = reason "first"
    a = x
    if c
      when a.sure -> say "handled"
    give a
"#,
        );
        assert_eq!(msgs.len(), 1, "give a must still be refused: {msgs:?}");
        assert!(msgs[0].contains("`a`"), "expected E020 on a: {msgs:?}");
    }

    #[test]
    fn second_gate_after_join_keeps_command_bound() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = command ["true"]
    if true
      if r.success
        say "ok"
    else
      say "no"
    if r.success
      give r.stdout
    else
      give "no"

fn main
  say t()
"#,
        );
        assert!(
            msgs.is_empty(),
            "second gate must still be recognised: {msgs:?}"
        );
    }

    #[test]
    fn unreachable_code_after_terminal_when_gets_no_e020() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    when a.sure -> give a
    else -> give "no"
    give a

fn main
  say t()
"#,
        );
        assert!(
            msgs.is_empty(),
            "unreachable give must not report E020: {msgs:?}"
        );
    }

    #[test]
    fn unreachable_code_after_nested_terminal_match_gets_no_e020() {
        let msgs = uncertain_errors(
            r#"
task terminal
  needs c: Bool
  gives Text
  do
    x = reason "answer"
    if c
      match x
        _ -> give x
    else
      match x
        _ -> give x
    give x
"#,
        );
        assert!(
            msgs.is_empty(),
            "unreachable give must not report E020: {msgs:?}"
        );
    }

    #[test]
    fn give_indexed_element_of_uncertain_list_is_e020() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = search "forge"
    give r[0]
"#,
        );
        assert_eq!(msgs.len(), 1, "give r[0] must be refused: {msgs:?}");
        assert!(msgs[0].contains("`r`"), "expected E020 on r: {msgs:?}");
    }

    #[test]
    fn give_field_of_indexed_uncertain_element_is_e020() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = reason "x"
    give r[0].id
"#,
        );
        assert_eq!(msgs.len(), 1, "give r[0].id must be refused: {msgs:?}");
    }

    #[test]
    fn for_binding_over_uncertain_list_is_tainted() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = search "forge"
    for item in r
      give item
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "loop variable over uncertain list must be tainted: {msgs:?}"
        );
        assert!(
            msgs[0].contains("`item`"),
            "expected E020 on item: {msgs:?}"
        );
    }

    #[test]
    fn field_of_tainted_for_binding_is_tainted() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = search "forge"
    for item in r
      give item.id
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "field of tainted loop variable must be tainted: {msgs:?}"
        );
    }

    #[test]
    fn for_binding_over_direct_oracle_call_is_tainted() {
        for iterable in [r#"search "forge""#, r#"(search "forge")"#] {
            let src = format!(
                r#"
task t
  gives Text
  do
    for item in {iterable}
      give item
"#
            );
            let msgs = uncertain_errors(&src);
            assert_eq!(
                msgs.len(),
                1,
                "direct oracle iterable `{iterable}` must taint item: {msgs:?}"
            );
        }
    }

    #[test]
    fn dispatch_on_list_before_loop_makes_binding_clean() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = search "forge"
    when r.sure -> say "ok"
    for item in r
      give item
"#,
        );
        assert!(
            msgs.is_empty(),
            "dispatch on list before loop must clean binding: {msgs:?}"
        );
    }

    #[test]
    fn dispatch_on_element_inside_loop_makes_give_clean() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = search "forge"
    for item in r
      when item.sure -> give item
      else -> give "no"
"#,
        );
        assert!(
            msgs.is_empty(),
            "dispatch on element inside loop must clean give: {msgs:?}"
        );
    }

    #[test]
    fn shadowed_outer_tainted_name_survives_clean_loop_binding() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = reason "outer"
    for x in [1]
      if true
        give x
    give x
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "clean loop binding must shadow outer taint and restore it after: {msgs:?}"
        );
        assert!(
            msgs[0].contains("`x`"),
            "expected E020 on outer x: {msgs:?}"
        );
    }

    #[test]
    fn shadowed_outer_clean_name_survives_tainted_loop_binding() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    x = "clean"
    r = reason "list"
    for x in r
      if true
        give x
    give x
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "tainted loop binding must shadow clean outer and restore it after: {msgs:?}"
        );
        assert!(
            msgs[0].contains("`x`"),
            "expected E020 inside loop: {msgs:?}"
        );
    }

    #[test]
    fn nested_loops_taint_inner_binding_and_restore_shadowed_name() {
        let propagated = uncertain_errors(
            r#"
task t
  gives Text
  do
    outer = search "outer"
    for a in outer
      for b in a
        give b
"#,
        );
        assert_eq!(
            propagated.len(),
            1,
            "nested loop binding must stay tainted: {propagated:?}"
        );
        assert!(
            propagated[0].contains("`b`"),
            "expected E020 on b: {propagated:?}"
        );

        let shadowed = uncertain_errors(
            r#"
task t
  gives Text
  do
    for x in [1]
      for x in reason "list"
        give x
      give x
"#,
        );
        assert_eq!(
            shadowed.len(),
            1,
            "inner tainted binding must not leak to outer loop binding: {shadowed:?}"
        );
    }

    #[test]
    fn loop_binding_is_not_a_command_gate_for_outer_result() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    r = command ["true"]
    for r in reason "list"
      if r.success
        give r
    if r.success
      give r.stdout
    else
      give "no"

fn main
  say t()
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "loop variable r must not be gated as the outer command result: {msgs:?}"
        );
    }

    #[test]
    fn shadowed_outer_alias_stays_linked_after_loop() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    for a in [1]
      say "hi"
    when b.sure -> say "ok"
    else -> say "no"
    give a
"#,
        );
        assert!(
            msgs.is_empty(),
            "dispatch on b must still clear its alias a after the loop: {msgs:?}"
        );
    }

    #[test]
    fn checking_alias_only_inside_loop_does_not_clear_shadowed_outer() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    for a in [1]
      when b.sure -> say "ok"
      else -> say "no"
    give a
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "loop may run zero times, so give a must stay refused: {msgs:?}"
        );
        assert!(msgs[0].contains("`a`"), "expected E020 on a: {msgs:?}");
    }

    #[test]
    fn rebound_alias_in_loop_does_not_clear_shadowed_outer() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    for a in [1]
      b = reason "y"
    when b.sure -> say "ok"
    else -> say "no"
    give a
"#,
        );
        assert_eq!(
            msgs.len(),
            1,
            "rebound b is a new value, so dispatch on b must not clear a: {msgs:?}"
        );
        assert!(msgs[0].contains("`a`"), "expected E020 on a: {msgs:?}");
    }

    #[test]
    fn for_binding_shadowing_uncertain_iterable_restores_outer() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "x"
    for a in a
      give a
    give a
"#,
        );
        assert_eq!(
            msgs.len(),
            2,
            "loop binding and restored outer a must both stay tainted: {msgs:?}"
        );
    }

    #[test]
    fn nested_loops_same_name_preserve_uncertain_outer_alias() {
        let msgs = uncertain_errors(
            r#"
task t
  gives Text
  do
    a = reason "outer"
    b = a
    for a in reason "outer list"
      for a in [1]
        say "inner"
    when b.sure -> say "ok"
    else -> say "no"
    give a
"#,
        );
        assert!(
            msgs.is_empty(),
            "nested loops with the same name must preserve outer a and its alias b: {msgs:?}"
        );
    }

    // ── W020: three-part when chain without else (#814) ─────────

    #[test]
    fn skill_value_on_one_path_does_not_split_an_alias_pair() {
        for (first, second) in [("a", "b"), ("b", "a")] {
            let msgs = uncertain_errors(&format!(
                r#"
task t
  needs c: Bool
  gives Text
  do
    a = reason "x"
    b = a
    if c
      {first} = skill.web.fetch("u")
      {second} = "literal"
    else
      say "keep"
    when a.sure -> say "sure"
    else -> say "other"
    give b
"#
            ));
            assert!(msgs.is_empty(), "{msgs:?}");
        }
    }

    #[test]
    fn w020_two_skill_values_joined_stay_separate() {
        assert_one_w020(
            r#"
task t
  needs c: Bool
  gives Text
  do
    a = skill.web.fetch("u")
    b = skill.web.fetch("v")
    if c
      say "yes"
    else
      say "no"
    when a.sure -> say "sure"
    else -> say "other"
    when b.sure -> give b
    when b.unsure -> give "unclear"
    when b.unreliable -> give "unreliable"
"#,
        );
    }

    #[test]
    fn w020_task_reason_three_part_chain_without_else() {
        assert_one_w020(
            r#"
task t
  gives Text
  do
    answer = reason "x"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
"#,
        );
    }

    #[test]
    fn w020_no_warning_with_else_or_shorter_chain_or_certain_value() {
        let with_else = r#"
task t
  gives Text
  do
    answer = reason "x"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
    else -> give "unknown"
"#;
        assert!(w020_warnings(with_else).is_empty());

        let short = r#"
task t
  gives Text
  do
    answer = reason "x"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
"#;
        assert!(
            w020_warnings(short).is_empty(),
            "shorter chains do not warn"
        );

        let certain = r#"
task t
  gives Text
  do
    answer = "text"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
"#;
        assert!(
            w020_warnings(certain).is_empty(),
            "certain values do not warn"
        );
    }

    #[test]
    fn w020_classify_skill_and_alias_but_not_search() {
        let classify = r#"
task t
  gives Text
  do
    label = classify "x" into ["a", "b"]
    when label.sure -> give label
    when label.unsure -> give "unclear"
    when label.unreliable -> give "unreliable"
"#;
        assert_one_w020(classify);

        let search = r#"
task t
  gives Text
  do
    result = search "x"
    when result.sure -> give result
    when result.unsure -> give "unclear"
    when result.unreliable -> give "unreliable"
"#;
        assert!(
            w020_warnings(search).is_empty(),
            "search always returns a known confidence"
        );

        let skill = r#"
agent a
  on start
    report = skill.demo.run("x")
    when report.sure -> say report
    when report.unsure -> say "unclear"
    when report.unreliable -> say "unreliable"
"#;
        assert_one_w020(skill);

        let alias = r#"
task t
  gives Text
  do
    a = reason "x"
    b = a
    when b.sure -> give b
    when b.unsure -> give "unclear"
    when b.unreliable -> give "unreliable"
"#;
        assert_one_w020(alias);
    }

    #[test]
    fn w020_does_not_warn_for_known_confidence_sources() {
        let sources = [
            ("search", r#"result = search "x""#),
            ("exec", r#"result = exec "echo hi""#),
            ("command", r#"result = command "echo hi""#),
            ("session", r#"result = session "s" agent "fake" prompt "p""#),
            ("file.read", r#"result = file.read("missing.txt")"#),
            ("toml.parse", r#"result = toml.parse("a = 1", "Cfg")"#),
            ("json.parse", r#"result = json.parse("[]", "Cfg")"#),
            ("command.status", r#"result = command.status("handle")"#),
            ("session.status", r#"result = session.status("session")"#),
        ];
        for (label, binding) in sources {
            let src = format!(
                r#"
task t
  gives Text
  do
    {binding}
    when result.sure -> give result
    when result.unsure -> give "unclear"
    when result.unreliable -> give "unreliable"
"#
            );
            let warns = w020_warnings(&src);
            assert!(warns.is_empty(), "{label}: {warns:?}");
        }
    }

    #[test]
    fn w020_warns_for_recall_and_knowledge_oracles() {
        let sources = [
            ("recall", r#"entry = recall "q""#),
            (
                "knowledge.query",
                r#"entry = knowledge.query(query: "q", max_tokens: 10)"#,
            ),
            (
                "knowledge.list",
                r#"entry = knowledge.list(query: "q", limit: 5)"#,
            ),
            (
                "knowledge.open",
                r#"entry = knowledge.open(id: "x", max_tokens: 10)"#,
            ),
        ];
        for (label, binding) in sources {
            let src = format!(
                r#"
task t
  gives Text
  do
    {binding}
    when entry.sure -> give "sure"
    when entry.unsure -> give "unsure"
    when entry.unreliable -> give "unreliable"
"#
            );
            let warns = w020_warnings(&src);
            assert_eq!(warns.len(), 1, "{label}: {warns:?}");
        }
    }

    #[test]
    fn w020_pool_warns_only_when_result_can_be_unknown() {
        let source = |strategy: &str, fallback: &str, call: &str| {
            format!(
                r#"
task Worker
  needs x: Text
  gives Text
  do
    give "ok"

task Fallback
  needs x: Text
  gives Text
  do
    give reason "x"

pool workers
  workers: Worker * 2
  strategy: {strategy}
{fallback}
task t
  gives Text
  do
    result = {call}
    when result.sure -> give "sure"
    when result.unsure -> give "unsure"
    when result.unreliable -> give "unreliable"
"#
            )
        };
        let warn_count = |src: &str| w020_warnings(src).len();

        assert_eq!(
            warn_count(&source("fastest", "", r#"workers.send("go", "x")"#)),
            1
        );
        assert_eq!(
            warn_count(&source("all", "", r#"workers.send("go", "x")"#)),
            1
        );
        assert_eq!(
            warn_count(&source("first(2)", "", r#"workers.send("go", "x")"#)),
            1
        );
        assert_eq!(
            warn_count(&source("fastest", "", r#"workers("go", "x")"#)),
            1
        );
        assert_eq!(
            warn_count(&source(
                "majority",
                "  fallback: Fallback\n",
                r#"workers.send("go", "x")"#
            )),
            1
        );
        assert_eq!(
            warn_count(&source("majority", "", r#"workers.send("go", "x")"#)),
            0
        );
        assert_eq!(
            warn_count(&source("quorum(2)", "", r#"workers.send("go", "x")"#)),
            0
        );
    }

    #[test]
    fn w020_skill_alias_warns_once_and_dispatch_clears_aliases() {
        let src = r#"
agent a
  on start
    report = skill.demo.run("x")
    copy = report
    when copy.sure -> say "sure"
    when copy.unsure -> say "unsure"
    when copy.unreliable -> say "unreliable"
    say "between"
    when report.sure -> say "sure"
    when report.unsure -> say "unsure"
    when report.unreliable -> say "unreliable"
"#;
        let warns = w020_warnings(src);
        assert_eq!(warns.len(), 1, "expected one W020, got: {warns:?}");
    }

    #[test]
    fn w020_handler_endpoint_and_flow_stage() {
        let handler = r#"
agent a
  on start
    answer = reason "x"
    when answer.sure -> say answer
    when answer.unsure -> say "unclear"
    when answer.unreliable -> say "unreliable"
"#;
        assert_one_w020(handler);

        let endpoint = r#"endpoint answer() -> Text
  answer = reason "x"
  when answer.sure -> give answer
  when answer.unsure -> give "unclear"
  when answer.unreliable -> give "unreliable"
"#;
        assert_one_w020(endpoint);

        let flow = r#"
flow f
  gives Text
  stage first
    answer = reason "x"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
"#;
        assert_one_w020(flow);
    }

    #[test]
    fn endpoint_enforces_e020_and_warns_w020() {
        // #871: endpoints follow the task E020 rule; before this, only the
        // unknown-chain warning surfaced (changed test, not weakened).
        let undispatch = r#"endpoint answer() -> Text
  answer = reason "x"
  give answer
"#;
        let all = diags(undispatch);
        assert_eq!(all.len(), 1, "expected one E020, got: {all:?}");
        assert_eq!(all[0].code, "E020");

        let chain = r#"endpoint answer() -> Text
  answer = reason "x"
  when answer.sure -> give answer
  when answer.unsure -> give "unclear"
  when answer.unreliable -> give "unreliable"
"#;
        let all = diags(chain);
        assert_eq!(all.len(), 1, "expected only the W020, got: {all:?}");
        assert_eq!(all[0].code, "W020");
    }

    #[test]
    fn every_statement_body_enforces_e020_with_task_rules() {
        let cases: [(&str, &str, bool); 7] = [
            ("raw answer", "answer = reason \"x\"\ngive answer", true),
            (
                "alias",
                "answer = reason \"x\"\ncopy = answer\ngive copy",
                true,
            ),
            (
                "template binding stays untainted like a task",
                "answer = reason \"x\"\ncopy = \"{answer}\"\ngive copy",
                false,
            ),
            (
                "nested if",
                "answer = reason \"x\"\nif true\n  give answer",
                true,
            ),
            (
                "nested for",
                "items = search \"x\"\nfor item in items\n  give item",
                true,
            ),
            (
                "nested match",
                "answer = reason \"x\"\nmatch 1\n  _ -> give answer",
                true,
            ),
            (
                "dispatched",
                "answer = reason \"x\"\nwhen answer.sure -> give answer\nelse -> give \"unknown\"",
                false,
            ),
        ];
        for kind in ["endpoint", "if_fails", "if_stuck"] {
            for (label, body, refused) in cases {
                let src = body_program(kind, body);
                let msgs = uncertain_errors(&src);
                assert_eq!(
                    !msgs.is_empty(),
                    refused,
                    "{kind} / {label}: expected E020={refused}, got: {msgs:?}\n{src}"
                );
            }
            let src = body_program(kind, "give reason \"x\"");
            let ds = diags(&src);
            assert!(
                ds.iter().any(|d| d.code == "E021"),
                "{kind}: inline oracle give must be E021: {ds:?}"
            );
        }
    }

    #[test]
    fn if_fails_sees_uncertainty_left_by_task_body() {
        let raw = "task t\n  gives Text\n  do\n    draft = reason \"x\"\n    say draft\n  if fails\n    give draft\n";
        assert_eq!(
            uncertain_errors(raw).len(),
            1,
            "if fails must see an uncertain task-body local"
        );

        let dispatched = "task t\n  gives Text\n  do\n    draft = reason \"x\"\n    when draft.sure -> say draft\n    else -> say \"no\"\n  if fails\n    give draft\n";
        assert!(
            uncertain_errors(dispatched).is_empty(),
            "a dispatched task-body local is clean in if fails"
        );
    }

    #[test]
    fn if_stuck_sees_uncertainty_left_by_handler_body() {
        let raw = "agent a\n  on start\n    draft = reason \"x\"\n    say draft\n  if stuck for 3 turns\n    give draft\n";
        assert_eq!(
            uncertain_errors(raw).len(),
            1,
            "if stuck must see an uncertain handler local"
        );

        let dispatched = "agent a\n  on start\n    draft = reason \"x\"\n    when draft.sure -> say draft\n    else -> say \"no\"\n  if stuck for 3 turns\n    give draft\n";
        assert!(
            uncertain_errors(dispatched).is_empty(),
            "a dispatched handler local is clean in if stuck"
        );
    }

    #[test]
    fn endpoint_parameters_are_certain() {
        let ds = diags("endpoint e(q: Text) -> Text\n  give \"answer: {q}\"\n");
        assert!(ds.is_empty(), "endpoint params stay certain: {ds:?}");
    }

    #[test]
    fn w020_fn_main() {
        assert_one_w020(
            r#"fn main
  answer = reason "x"
  when answer.sure -> say answer
  when answer.unsure -> say "unclear"
  when answer.unreliable -> say "unreliable"
"#,
        );
    }

    #[test]
    fn w020_sure_above_counts_and_mixed_subjects_do_not_warn() {
        let above = r#"
task t
  gives Text
  do
    answer = reason "x"
    when answer.sure(above: 0.9) -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
"#;
        assert_one_w020(above);

        let mixed = r#"
task t
  gives Text
  do
    a = reason "x"
    b = reason "y"
    when a.sure -> give a
    when a.unsure -> give "unclear"
    when b.unreliable -> give "unreliable"
"#;
        assert!(w020_warnings(mixed).is_empty(), "one value only");
    }

    #[test]
    fn examples_workflows_and_templates_are_free_of_w020() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut stack = vec![
            root.join("examples"),
            root.join("workflows"),
            root.join("templates"),
        ];
        let mut checked = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "forge") {
                    checked += 1;
                    let src = std::fs::read_to_string(&path).expect("read program");
                    if let Ok(program) = parse(&src) {
                        let warns: Vec<_> = check(&program, path.to_str().unwrap_or(""))
                            .into_iter()
                            .filter(|d| d.code == "W020")
                            .collect();
                        assert!(warns.is_empty(), "{} warns: {warns:?}", path.display());
                    }
                }
            }
        }
        assert!(
            checked > 20,
            "expected to scan many programs, got {checked}"
        );
    }
}
