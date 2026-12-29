// FORGE uncertain checker — Principle I (Honesty) enforcement
// Detects oracle results (reason/classify/search) used without
// confidence dispatch (when/match). See issue #26.

use std::collections::{HashMap, HashSet};

use crate::ast::{Expr, Program, Spanned, Stmt, TaskBody, TopLevel};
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
            TopLevel::FnMain(d) => {
                check_stmts(&d.body, file, &mut diagnostics);
            }
            // Pure functions can't use oracle ops (caught by pure_checker).
            // Other declarations have no statement bodies to check.
            _ => {}
        }
    }

    diagnostics
}

// ── Taint tracking ──────────────────────────────────────────────

fn check_stmts(stmts: &[Spanned<Stmt>], file: &str, diagnostics: &mut Vec<Diagnostic>) {
    // Name -> origin id of the oracle value it holds. Aliases share the
    // source's origin, so clearing one name clears all of them.
    let mut tainted: HashMap<String, usize> = HashMap::new();
    let mut next_origin = 0usize;
    // #484: names last bound from a `command`/`exec` result. Their
    // `.success` / `.exit_code` field is a deterministic verdict, so branching
    // on it satisfies the confidence gate too (see the IfElse arm).
    let mut command_bound: HashSet<String> = HashSet::new();

    for stmt in stmts {
        check_stmt(
            stmt,
            &mut tainted,
            &mut command_bound,
            &mut next_origin,
            file,
            diagnostics,
        );
    }
}

fn check_stmt(
    stmt: &Spanned<Stmt>,
    tainted: &mut HashMap<String, usize>,
    command_bound: &mut HashSet<String>,
    next_origin: &mut usize,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match &stmt.node {
        Stmt::Bind(name, expr) => {
            if expr_is_oracle(expr) {
                *next_origin += 1;
                tainted.insert(name.node.clone(), *next_origin);
                // Only a foreground `command` record exposes `.success` /
                // `.exit_code`, so only it can be dispatched by reading them.
                if super::command_gate_checker::is_command_record(expr) {
                    command_bound.insert(name.node.clone());
                } else {
                    command_bound.remove(&name.node);
                }
            } else if let Some(source) = plain_name(expr) {
                // Plain alias (also parenthesised): the new name holds the
                // same value, so it shares the source's origin. Rebinding
                // either name later changes only that name.
                if let Some(&origin) = tainted.get(source) {
                    let was_command_bound = command_bound.contains(source);
                    tainted.insert(name.node.clone(), origin);
                    if was_command_bound {
                        command_bound.insert(name.node.clone());
                    } else {
                        command_bound.remove(&name.node);
                    }
                } else {
                    tainted.remove(&name.node);
                    command_bound.remove(&name.node);
                }
            } else {
                // Reassignment to non-oracle clears taint
                tainted.remove(&name.node);
                command_bound.remove(&name.node);
            }
        }
        Stmt::Give(expr, _metas) => {
            // Inline oracle in give: always an error
            if expr_is_oracle(expr) {
                emit_inline_oracle_error(expr, file, diagnostics);
            } else if let Some(name) = expr_tainted_name(expr, tainted) {
                emit_unhandled_error(&name, expr, file, diagnostics);
            }
        }
        Stmt::Say(_) | Stmt::ExprStmt(_) => {
            // say/expr of tainted value is fine — it's give that
            // promotes uncertain<T> to T.
        }
        Stmt::When(when) => {
            // When dispatches on a confidence predicate — clear taint
            // for the subject variable and every alias of the same value.
            for clause in &when.clauses {
                let subject = &clause.node.predicate.node.subject.node;
                clear_origin(tainted, command_bound, subject);
            }
            // Recurse into when/else bodies (they inherit the cleared taint)
            for clause in &when.clauses {
                check_stmt(
                    &clause.node.body,
                    tainted,
                    command_bound,
                    next_origin,
                    file,
                    diagnostics,
                );
            }
            if let Some(else_clause) = &when.else_body {
                check_stmt(
                    &else_clause.node.body,
                    tainted,
                    command_bound,
                    next_origin,
                    file,
                    diagnostics,
                );
            }
        }
        Stmt::Match(m) => {
            // Match on a tainted subject dispatches the uncertainty, and
            // `match r.exit_code` / `match r.success` on a direct foreground
            // `command` is the same deterministic gate as the IfElse arm.
            let mut reads = HashSet::new();
            super::command_gate_checker::collect_gate_reads(&m.subject, command_bound, &mut reads);
            if let Expr::Ident(name) = &m.subject.node {
                clear_origin(tainted, command_bound, name);
            }
            for name in reads {
                clear_origin(tainted, command_bound, &name);
            }
            for arm in &m.arms {
                check_stmt(
                    &arm.node.body,
                    tainted,
                    command_bound,
                    next_origin,
                    file,
                    diagnostics,
                );
            }
        }
        Stmt::IfElse(ie) => {
            // #484: `if x.success` / `if x.exit_code != 0` on a command result
            // is the deterministic verdict, so it also dispatches the
            // confidence uncertainty — no extra `when x.sure` gate is needed.
            let mut reads = HashSet::new();
            super::command_gate_checker::collect_gate_reads(
                &ie.condition,
                command_bound,
                &mut reads,
            );
            for (cond, _) in &ie.else_ifs {
                super::command_gate_checker::collect_gate_reads(cond, command_bound, &mut reads);
            }
            for name in reads {
                clear_origin(tainted, command_bound, &name);
            }
            for s in &ie.then_body {
                check_stmt(s, tainted, command_bound, next_origin, file, diagnostics);
            }
            for (_cond, body) in &ie.else_ifs {
                for s in body {
                    check_stmt(s, tainted, command_bound, next_origin, file, diagnostics);
                }
            }
            if let Some(body) = &ie.else_body {
                for s in body {
                    check_stmt(s, tainted, command_bound, next_origin, file, diagnostics);
                }
            }
        }
        Stmt::For(f) => {
            for s in &f.body {
                check_stmt(s, tainted, command_bound, next_origin, file, diagnostics);
            }
        }
        // Other statements don't interact with taint tracking
        _ => {}
    }
}

/// Clear the taint of `name` and every other name bound to the same
/// origin value.
fn clear_origin(
    tainted: &mut HashMap<String, usize>,
    command_bound: &mut HashSet<String>,
    name: &str,
) {
    let Some(&origin) = tainted.get(name) else {
        return;
    };
    let names: Vec<String> = tainted
        .iter()
        .filter(|(_, o)| **o == origin)
        .map(|(n, _)| n.clone())
        .collect();
    for n in &names {
        command_bound.remove(n);
    }
    tainted.retain(|_, o| *o != origin);
}

/// The name bound by a plain (possibly parenthesised) identifier, if any.
fn plain_name(mut expr: &Spanned<Expr>) -> Option<&str> {
    loop {
        match &expr.node {
            Expr::Paren(inner) => expr = inner,
            Expr::Ident(name) => return Some(name),
            _ => return None,
        }
    }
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
    ) || expr.node.knowledge_query_args().is_some()
}

/// If the expression references a tainted variable (directly or via
/// field access), return that variable's name.
fn expr_tainted_name(expr: &Spanned<Expr>, tainted: &HashMap<String, usize>) -> Option<String> {
    match &expr.node {
        Expr::Ident(name) => {
            if tainted.contains_key(name) {
                Some(name.clone())
            } else {
                None
            }
        }
        Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) => expr_tainted_name(inner, tainted),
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
}
