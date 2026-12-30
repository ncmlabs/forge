// FORGE pure checker
// See issue #16 for full specification

use std::collections::HashSet;

use crate::ast::{
    CallArg, Expr, FindKind, LearnSource, Program, Spanned, SpawnOption, Stmt, TemplatePart,
    TopLevel,
};
use crate::diagnostic::Diagnostic;
use crate::resolver::{is_pure_builtin, CapabilityRegistry};

// ── Errors ───────────────────────────────────────────────────

#[derive(Debug)]
pub enum CheckError {
    /// reason/classify/search inside a pure function
    PureUsesLlm {
        name: String,
        op: &'static str,
        span_start: usize,
        span_end: usize,
    },
    /// try...or expression inside a pure function
    PureUsesTryOr {
        name: String,
        span_start: usize,
        span_end: usize,
    },
    /// escalate statement inside a pure function
    PureEscalates {
        name: String,
        span_start: usize,
        span_end: usize,
    },
    /// side-effecting statement inside a pure function
    PurePerformsSideEffect {
        name: String,
        statement: &'static str,
        span_start: usize,
        span_end: usize,
    },
    /// call to a non-pure declaration (task, flow, pool) from a pure function
    PureCallsTask {
        name: String,
        kind: &'static str,
        callee: String,
        span_start: usize,
        span_end: usize,
    },
    /// call to a non-pure built-in capability from a pure function
    PureCallsImpureCapability {
        name: String,
        capability: String,
        span_start: usize,
        span_end: usize,
    },
}

impl CheckError {
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        match self {
            CheckError::PureUsesLlm {
                name,
                op,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E030",
                file,
                format!("pure function `{}` cannot use `{}`", name, op),
                *span_start..*span_end,
                format!(
                    "`{}` is an LLM operation, not allowed in pure functions",
                    op
                ),
            )
            .with_help("move this operation to a `task` instead"),
            CheckError::PureUsesTryOr {
                name,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E031",
                file,
                format!("pure function `{}` cannot use `try...or`", name),
                *span_start..*span_end,
                "`try...or` wraps stochastic operations, not allowed in pure functions",
            )
            .with_help("pure functions are deterministic — remove the try/or fallback"),
            CheckError::PureEscalates {
                name,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E032",
                file,
                format!("pure function `{}` cannot use `escalate`", name),
                *span_start..*span_end,
                "`escalate` is a side effect, not allowed in pure functions",
            )
            .with_help("move escalation logic to a `task` instead"),
            CheckError::PurePerformsSideEffect {
                name,
                statement,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E034",
                file,
                format!("pure function `{}` cannot use `{}`", name, statement),
                *span_start..*span_end,
                format!(
                    "`{}` is a side effect, not allowed in pure functions",
                    statement
                ),
            )
            .with_help("move side effects to a `task` instead"),
            CheckError::PureCallsTask {
                name,
                kind,
                callee,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E033",
                file,
                format!("pure function `{}` cannot call {} `{}`", name, kind, callee),
                *span_start..*span_end,
                format!(
                    "`{}` is a {} that may reach an LLM or an agent, not callable from pure",
                    callee, kind
                ),
            )
            .with_help("pure functions can only call other pure functions"),
            CheckError::PureCallsImpureCapability {
                name,
                capability,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E034",
                file,
                format!("pure function `{}` cannot call `{}`", name, capability),
                *span_start..*span_end,
                format!(
                    "`{}` is a built-in capability that is not pure, not allowed in pure functions",
                    capability
                ),
            )
            .with_help("move this call to a `task` or use a pure built-in capability"),
        }
    }
}

// ── Checker ──────────────────────────────────────────────────

struct CheckContext {
    task_names: HashSet<String>,
    pure_names: HashSet<String>,
    flow_names: HashSet<String>,
    pool_names: HashSet<String>,
    registry: CapabilityRegistry,
}

impl CheckContext {
    fn new(program: &Program) -> Self {
        let mut task_names = HashSet::new();
        let mut pure_names = HashSet::new();
        let mut flow_names = HashSet::new();
        let mut pool_names = HashSet::new();
        for item in &program.items {
            match &item.node {
                TopLevel::Task(task) => {
                    task_names.insert(task.name.node.clone());
                }
                TopLevel::Pure(pure) => {
                    pure_names.insert(pure.name.node.clone());
                }
                TopLevel::Flow(flow) => {
                    flow_names.insert(flow.name.node.clone());
                }
                TopLevel::Pool(pool) => {
                    pool_names.insert(pool.name.node.clone());
                }
                _ => {}
            }
        }
        Self {
            task_names,
            pure_names,
            flow_names,
            pool_names,
            registry: CapabilityRegistry::builtin(),
        }
    }

    /// Runtime call precedence for a bare call target: task, pure, flow, pool.
    fn impure_call_kind(&self, name: &str) -> Option<&'static str> {
        if self.task_names.contains(name) {
            Some("task")
        } else if self.pure_names.contains(name) {
            None
        } else if self.flow_names.contains(name) {
            Some("flow")
        } else if self.pool_names.contains(name) {
            Some("pool")
        } else {
            None
        }
    }
}

pub fn check(program: &Program) -> Vec<CheckError> {
    let ctx = CheckContext::new(program);
    let mut errors = Vec::new();

    for item in &program.items {
        if let TopLevel::Pure(pure) = &item.node {
            check_pure_body(&pure.name.node, &pure.body, &ctx, &mut errors);
        }
    }

    errors
}

fn check_pure_body(
    fn_name: &str,
    stmts: &[Spanned<Stmt>],
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    for stmt in stmts {
        check_pure_stmt(fn_name, stmt, ctx, errors);
    }
}

fn check_pure_stmt(
    fn_name: &str,
    stmt: &Spanned<Stmt>,
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    match &stmt.node {
        Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
            check_pure_expr(fn_name, expr, ctx, errors);
        }
        Stmt::Give(expr, metas) => {
            check_pure_expr(fn_name, expr, ctx, errors);
            for meta in metas {
                check_pure_expr(fn_name, &meta.node.value, ctx, errors);
            }
        }
        Stmt::Escalate(_) => {
            errors.push(CheckError::PureEscalates {
                name: fn_name.to_string(),
                span_start: stmt.span.start,
                span_end: stmt.span.end,
            });
        }
        Stmt::When(when) => {
            // The confidence predicate is an identifier plus a level (no
            // expression), so only the clause bodies can contain calls.
            for clause in &when.clauses {
                check_pure_stmt(fn_name, &clause.node.body, ctx, errors);
            }
            if let Some(else_clause) = &when.else_body {
                check_pure_stmt(fn_name, &else_clause.node.body, ctx, errors);
            }
        }
        Stmt::Match(m) => {
            check_pure_expr(fn_name, &m.subject, ctx, errors);
            for arm in &m.arms {
                check_pure_stmt(fn_name, &arm.node.body, ctx, errors);
            }
        }
        Stmt::IfElse(ie) => {
            check_pure_expr(fn_name, &ie.condition, ctx, errors);
            for s in &ie.then_body {
                check_pure_stmt(fn_name, s, ctx, errors);
            }
            for (cond, body) in &ie.else_ifs {
                check_pure_expr(fn_name, cond, ctx, errors);
                for s in body {
                    check_pure_stmt(fn_name, s, ctx, errors);
                }
            }
            if let Some(body) = &ie.else_body {
                for s in body {
                    check_pure_stmt(fn_name, s, ctx, errors);
                }
            }
        }
        Stmt::For(f) => {
            check_pure_expr(fn_name, &f.iterable, ctx, errors);
            for s in &f.body {
                check_pure_stmt(fn_name, s, ctx, errors);
            }
        }
        Stmt::Forward(a, b) => {
            check_pure_expr(fn_name, a, ctx, errors);
            check_pure_expr(fn_name, b, ctx, errors);
            side_effect(fn_name, "forward", stmt, errors);
        }
        Stmt::Emit(_, args) => {
            check_call_args(fn_name, args, ctx, errors);
            side_effect(fn_name, "emit", stmt, errors);
        }
        Stmt::MemoryUpdate(_, index, value) => {
            if let Some(index) = index {
                check_pure_expr(fn_name, index, ctx, errors);
            }
            check_pure_expr(fn_name, value, ctx, errors);
            side_effect(fn_name, "memory update", stmt, errors);
        }
        Stmt::TransitionTo(_) => {
            side_effect(fn_name, "transition", stmt, errors);
        }
        Stmt::StartTimer { context, .. } => {
            if let Some(context) = context {
                check_pure_expr(fn_name, context, ctx, errors);
            }
            side_effect(fn_name, "start timer", stmt, errors);
        }
        Stmt::CancelTimer { context, .. } => {
            if let Some(context) = context {
                check_pure_expr(fn_name, context, ctx, errors);
            }
            side_effect(fn_name, "cancel timer", stmt, errors);
        }
        Stmt::ResetTimer(_) => {
            side_effect(fn_name, "reset timer", stmt, errors);
        }
        Stmt::Learn(source, category) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "learn",
                span_start: stmt.span.start,
                span_end: stmt.span.end,
            });
            match &source.node {
                LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                    check_pure_expr(fn_name, expr, ctx, errors);
                }
                LearnSource::FromInteraction(args) => {
                    check_call_args(fn_name, args, ctx, errors);
                }
            }
            if let Some(category) = category {
                check_pure_expr(fn_name, category, ctx, errors);
            }
        }
        Stmt::Spawn(spawn) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "spawn",
                span_start: stmt.span.start,
                span_end: stmt.span.end,
            });
            if let Some(alias) = &spawn.alias {
                check_pure_expr(fn_name, alias, ctx, errors);
            }
            for option in &spawn.options {
                match &option.node {
                    SpawnOption::KnowledgeFilter(expr) | SpawnOption::ConfidenceCap(expr) => {
                        check_pure_expr(fn_name, expr, ctx, errors);
                    }
                    SpawnOption::MemoryInit(_, expr) => {
                        check_pure_expr(fn_name, expr, ctx, errors);
                    }
                    SpawnOption::Isolate(isolate) => {
                        check_pure_expr(fn_name, &isolate.branch, ctx, errors);
                    }
                }
            }
        }
        Stmt::Retire(retire) => {
            if let Some(target) = &retire.target {
                check_pure_expr(fn_name, target, ctx, errors);
            }
            if let Some(export) = &retire.knowledge_export {
                check_pure_expr(fn_name, export, ctx, errors);
            }
            side_effect(fn_name, "retire", stmt, errors);
        }
    }
}

fn side_effect(
    fn_name: &str,
    statement: &'static str,
    stmt: &Spanned<Stmt>,
    errors: &mut Vec<CheckError>,
) {
    errors.push(CheckError::PurePerformsSideEffect {
        name: fn_name.to_string(),
        statement,
        span_start: stmt.span.start,
        span_end: stmt.span.end,
    });
}

fn check_call_args(
    fn_name: &str,
    args: &[Spanned<CallArg>],
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    for arg in args {
        check_pure_expr(fn_name, &arg.node.value, ctx, errors);
    }
}

fn check_pure_expr(
    fn_name: &str,
    expr: &Spanned<Expr>,
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    match &expr.node {
        Expr::Reason(r) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "reason",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, &r.prompt, ctx, errors);
        }
        Expr::Classify(c) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "classify",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, &c.input, ctx, errors);
        }
        Expr::Search(inner) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "search",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, inner, ctx, errors);
        }
        Expr::Recall(inner) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "recall",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, inner, ctx, errors);
        }
        Expr::TryOr(a, b) => {
            errors.push(CheckError::PureUsesTryOr {
                name: fn_name.to_string(),
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, a, ctx, errors);
            check_pure_expr(fn_name, b, ctx, errors);
        }
        Expr::Call(c) => {
            if let Some(kind) = ctx.impure_call_kind(&c.name.node) {
                errors.push(CheckError::PureCallsTask {
                    name: fn_name.to_string(),
                    kind,
                    callee: c.name.node.clone(),
                    span_start: c.name.span.start,
                    span_end: c.name.span.end,
                });
            }
            check_call_args(fn_name, &c.args, ctx, errors);
        }
        Expr::Compose(parts) | Expr::FanOut(parts) => {
            for p in parts {
                check_pure_expr(fn_name, p, ctx, errors);
            }
        }
        Expr::BinOp(..) => {
            crate::ast::walk_binop_operands(expr, &mut |child| {
                check_pure_expr(fn_name, child, ctx, errors);
            });
        }
        Expr::Index(a, b) => {
            check_pure_expr(fn_name, a, ctx, errors);
            check_pure_expr(fn_name, b, ctx, errors);
        }
        Expr::UnaryOp(_, a) | Expr::Paren(a) | Expr::FieldAccess(a, _) | Expr::GlobAccess(a) => {
            check_pure_expr(fn_name, a, ctx, errors);
        }
        Expr::MethodCall(inner, method, args) => {
            // Runtime shape for a skill call is exactly
            // `skill.<namespace>.<method>(...)`; `skill.name` is an ordinary
            // field access and a local named `skill` does not shadow a call.
            let is_skill_call = matches!(
                &inner.node,
                Expr::FieldAccess(target, _)
                    if matches!(&target.node, Expr::Ident(prefix) if prefix == "skill")
            );
            // Runtime precedence: a registered namespace.method capability
            // wins over a local value named after that namespace; otherwise
            // the expression is an ordinary value method call.
            let capability = if let Expr::Ident(ns) = &inner.node {
                let full_name = format!("{}.{}", ns, method.node);
                ctx.registry.resolve(&full_name).map(|_| full_name)
            } else {
                None
            };
            if is_skill_call {
                errors.push(CheckError::PureUsesLlm {
                    name: fn_name.to_string(),
                    op: "skill",
                    span_start: expr.span.start,
                    span_end: expr.span.end,
                });
            } else if let Some(capability) = capability {
                if !is_pure_builtin(&capability) {
                    errors.push(CheckError::PureCallsImpureCapability {
                        name: fn_name.to_string(),
                        capability,
                        span_start: expr.span.start,
                        span_end: expr.span.end,
                    });
                }
            } else if method.node == "send" {
                if let Expr::Ident(pool_name) = &inner.node {
                    if ctx.pool_names.contains(pool_name) {
                        errors.push(CheckError::PureCallsTask {
                            name: fn_name.to_string(),
                            kind: "pool",
                            callee: pool_name.clone(),
                            span_start: expr.span.start,
                            span_end: expr.span.end,
                        });
                    }
                }
            }
            check_pure_expr(fn_name, inner, ctx, errors);
            check_call_args(fn_name, args, ctx, errors);
        }
        Expr::Constructor(c) => {
            check_call_args(fn_name, &c.args, ctx, errors);
        }
        Expr::ArrayLit(elems) => {
            for e in elems {
                check_pure_expr(fn_name, e, ctx, errors);
            }
        }
        Expr::Template(parts) => {
            for part in parts {
                match &part.node {
                    TemplatePart::Interp(inner) | TemplatePart::RawInterp(inner) => {
                        check_pure_expr(fn_name, inner, ctx, errors);
                    }
                    _ => {}
                }
            }
        }
        Expr::Find(f) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "find",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            if let FindKind::ByAlias(inner) = &f.kind {
                check_pure_expr(fn_name, inner, ctx, errors);
            }
        }
        Expr::Exec(inner) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "exec",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, inner, ctx, errors);
        }
        Expr::Command(command) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "command",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, &command.cmd, ctx, errors);
            if let Some(working_dir) = &command.working_dir {
                check_pure_expr(fn_name, working_dir, ctx, errors);
            }
            if let Some(env) = &command.env {
                for entry in env {
                    check_pure_expr(fn_name, &entry.node.value, ctx, errors);
                }
            }
        }
        Expr::CommandMethod(method, args) => {
            let capability = format!("command.{}", method.node);
            if ctx.registry.resolve(&capability).is_some() {
                if !is_pure_builtin(&capability) {
                    errors.push(CheckError::PureCallsImpureCapability {
                        name: fn_name.to_string(),
                        capability,
                        span_start: expr.span.start,
                        span_end: expr.span.end,
                    });
                }
            } else {
                errors.push(CheckError::PureUsesLlm {
                    name: fn_name.to_string(),
                    op: "command",
                    span_start: expr.span.start,
                    span_end: expr.span.end,
                });
            }
            check_call_args(fn_name, args, ctx, errors);
        }
        Expr::SessionMethod(_, args) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "session",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_call_args(fn_name, args, ctx, errors);
        }
        Expr::Session(session) => {
            errors.push(CheckError::PureUsesLlm {
                name: fn_name.to_string(),
                op: "session",
                span_start: expr.span.start,
                span_end: expr.span.end,
            });
            check_pure_expr(fn_name, &session.name, ctx, errors);
            if let Some(agent) = &session.agent {
                check_pure_expr(fn_name, agent, ctx, errors);
            }
            if let Some(prompt) = &session.prompt {
                check_pure_expr(fn_name, prompt, ctx, errors);
            }
            if let Some(tools) = &session.tools {
                check_pure_expr(fn_name, tools, ctx, errors);
            }
            if let Some(budget) = &session.budget {
                check_pure_expr(fn_name, budget, ctx, errors);
            }
            for hook in [&session.on_progress, &session.on_complete]
                .into_iter()
                .flatten()
            {
                check_call_args(fn_name, &hook.node.args, ctx, errors);
            }
            if let Some(isolate) = &session.isolate {
                check_pure_expr(fn_name, &isolate.branch, ctx, errors);
            }
        }
        // Leaves: literals, idents, type access — always pure
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::Ident(_) | Expr::TypeAccess(_, _) => {}
    }
}
