// FORGE pure checker
// See issue #16 for full specification

use std::collections::HashSet;

use crate::ast::{
    CallArg, Expr, FindKind, LearnSource, Program, Span, Spanned, SpawnOption, Stmt, TemplatePart,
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
    /// forbidden operation in a transition condition
    ConditionForbidden {
        from: String,
        to: String,
        operation: String,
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
            CheckError::ConditionForbidden {
                from,
                to,
                operation,
                span_start,
                span_end,
            } => Diagnostic::error(
                "E048",
                file,
                format!(
                    "condition of transition from '{from}' to '{to}' cannot {operation}"
                ),
                *span_start..*span_end,
                "not allowed in a transition condition",
            )
            .with_help(
                "conditions may use `memory.<field>`, literals, `pure` declarations and side-effect-free built-ins only",
            ),
        }
    }
}

/// What the expression walker enforces: a `pure` body or a transition
/// condition. Both forbid the same operations; only the diagnostic differs.
enum Target<'a> {
    Pure(&'a str),
    Condition { from: &'a str, to: &'a str },
}

impl Target<'_> {
    fn is_condition(&self) -> bool {
        matches!(self, Target::Condition { .. })
    }

    fn reject_condition(&self, errors: &mut Vec<CheckError>, operation: String, span: Span) {
        let Target::Condition { from, to } = self else {
            unreachable!("reject_condition called outside a transition condition")
        };
        errors.push(CheckError::ConditionForbidden {
            from: (*from).to_string(),
            to: (*to).to_string(),
            operation,
            span_start: span.start,
            span_end: span.end,
        });
    }

    fn reject_llm(&self, errors: &mut Vec<CheckError>, op: &'static str, span: Span) {
        match self {
            Target::Pure(name) => errors.push(CheckError::PureUsesLlm {
                name: name.to_string(),
                op,
                span_start: span.start,
                span_end: span.end,
            }),
            Target::Condition { .. } => self.reject_condition(errors, format!("use `{op}`"), span),
        }
    }

    fn reject_try_or(&self, errors: &mut Vec<CheckError>, span: Span) {
        match self {
            Target::Pure(name) => errors.push(CheckError::PureUsesTryOr {
                name: name.to_string(),
                span_start: span.start,
                span_end: span.end,
            }),
            Target::Condition { .. } => {
                self.reject_condition(errors, "use `try...or`".to_string(), span)
            }
        }
    }

    fn reject_call(
        &self,
        errors: &mut Vec<CheckError>,
        kind: &'static str,
        callee: &str,
        span: Span,
    ) {
        match self {
            Target::Pure(name) => errors.push(CheckError::PureCallsTask {
                name: name.to_string(),
                kind,
                callee: callee.to_string(),
                span_start: span.start,
                span_end: span.end,
            }),
            Target::Condition { .. } => {
                self.reject_condition(errors, format!("call {kind} `{callee}`"), span)
            }
        }
    }

    fn reject_pool(&self, errors: &mut Vec<CheckError>, pool: &str, span: Span) {
        match self {
            Target::Pure(name) => errors.push(CheckError::PureCallsTask {
                name: name.to_string(),
                kind: "pool",
                callee: pool.to_string(),
                span_start: span.start,
                span_end: span.end,
            }),
            Target::Condition { .. } => {
                self.reject_condition(errors, format!("use pool `{pool}`"), span)
            }
        }
    }

    fn reject_capability(&self, errors: &mut Vec<CheckError>, capability: &str, span: Span) {
        match self {
            Target::Pure(name) => errors.push(CheckError::PureCallsImpureCapability {
                name: name.to_string(),
                capability: capability.to_string(),
                span_start: span.start,
                span_end: span.end,
            }),
            Target::Condition { .. } => {
                self.reject_condition(errors, format!("call `{capability}`"), span)
            }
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
    for item in &program.items {
        if let TopLevel::States(states) = &item.node {
            for transition in &states.transitions {
                if let Some(condition) = &transition.node.condition {
                    let target = Target::Condition {
                        from: &transition.node.from.node,
                        to: &transition.node.to.node,
                    };
                    check_expr(&target, condition, &ctx, &mut errors);
                }
            }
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
    let target = Target::Pure(fn_name);
    match &stmt.node {
        Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
            check_expr(&target, expr, ctx, errors);
        }
        Stmt::Give(expr, metas) => {
            check_expr(&target, expr, ctx, errors);
            for meta in metas {
                check_expr(&target, &meta.node.value, ctx, errors);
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
            check_expr(&target, &m.subject, ctx, errors);
            for arm in &m.arms {
                check_pure_stmt(fn_name, &arm.node.body, ctx, errors);
            }
        }
        Stmt::IfElse(ie) => {
            check_expr(&target, &ie.condition, ctx, errors);
            for s in &ie.then_body {
                check_pure_stmt(fn_name, s, ctx, errors);
            }
            for (cond, body) in &ie.else_ifs {
                check_expr(&target, cond, ctx, errors);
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
            check_expr(&target, &f.iterable, ctx, errors);
            for s in &f.body {
                check_pure_stmt(fn_name, s, ctx, errors);
            }
        }
        Stmt::Forward(a, b) => {
            check_expr(&target, a, ctx, errors);
            check_expr(&target, b, ctx, errors);
            side_effect(fn_name, "forward", stmt, errors);
        }
        Stmt::Emit(_, args) => {
            check_call_args(&target, args, ctx, errors);
            side_effect(fn_name, "emit", stmt, errors);
        }
        Stmt::MemoryUpdate(_, index, value) => {
            if let Some(index) = index {
                check_expr(&target, index, ctx, errors);
            }
            check_expr(&target, value, ctx, errors);
            side_effect(fn_name, "memory update", stmt, errors);
        }
        Stmt::TransitionTo(_) => {
            side_effect(fn_name, "transition", stmt, errors);
        }
        Stmt::StartTimer { context, .. } => {
            if let Some(context) = context {
                check_expr(&target, context, ctx, errors);
            }
            side_effect(fn_name, "start timer", stmt, errors);
        }
        Stmt::CancelTimer { context, .. } => {
            if let Some(context) = context {
                check_expr(&target, context, ctx, errors);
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
                    check_expr(&target, expr, ctx, errors);
                }
                LearnSource::FromInteraction(args) => {
                    check_call_args(&target, args, ctx, errors);
                }
            }
            if let Some(category) = category {
                check_expr(&target, category, ctx, errors);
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
                check_expr(&target, alias, ctx, errors);
            }
            for option in &spawn.options {
                match &option.node {
                    SpawnOption::KnowledgeFilter(expr) | SpawnOption::ConfidenceCap(expr) => {
                        check_expr(&target, expr, ctx, errors);
                    }
                    SpawnOption::MemoryInit(_, expr) => {
                        check_expr(&target, expr, ctx, errors);
                    }
                    SpawnOption::Isolate(isolate) => {
                        check_expr(&target, &isolate.branch, ctx, errors);
                    }
                }
            }
        }
        Stmt::Retire(retire) => {
            if let Some(retire_target) = &retire.target {
                check_expr(&target, retire_target, ctx, errors);
            }
            if let Some(export) = &retire.knowledge_export {
                check_expr(&target, export, ctx, errors);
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
    target: &Target,
    args: &[Spanned<CallArg>],
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    for arg in args {
        check_expr(target, &arg.node.value, ctx, errors);
    }
}

fn check_expr(
    target: &Target,
    expr: &Spanned<Expr>,
    ctx: &CheckContext,
    errors: &mut Vec<CheckError>,
) {
    match &expr.node {
        Expr::Reason(r) => {
            target.reject_llm(errors, "reason", expr.span);
            check_expr(target, &r.prompt, ctx, errors);
        }
        Expr::Classify(c) => {
            target.reject_llm(errors, "classify", expr.span);
            check_expr(target, &c.input, ctx, errors);
        }
        Expr::Search(inner) => {
            target.reject_llm(errors, "search", expr.span);
            check_expr(target, inner, ctx, errors);
        }
        Expr::Recall(inner) => {
            target.reject_llm(errors, "recall", expr.span);
            check_expr(target, inner, ctx, errors);
        }
        Expr::TryOr(a, b) => {
            target.reject_try_or(errors, expr.span);
            check_expr(target, a, ctx, errors);
            check_expr(target, b, ctx, errors);
        }
        Expr::Call(c) => {
            if let Some(kind) = ctx.impure_call_kind(&c.name.node) {
                if kind == "pool" {
                    target.reject_pool(errors, &c.name.node, c.name.span);
                } else {
                    target.reject_call(errors, kind, &c.name.node, c.name.span);
                }
            }
            check_call_args(target, &c.args, ctx, errors);
        }
        Expr::Compose(parts) | Expr::FanOut(parts) => {
            for p in parts {
                check_expr(target, p, ctx, errors);
            }
        }
        Expr::BinOp(..) => {
            crate::ast::walk_binop_operands(expr, &mut |child| {
                check_expr(target, child, ctx, errors);
            });
        }
        Expr::Index(a, b) => {
            check_expr(target, a, ctx, errors);
            check_expr(target, b, ctx, errors);
        }
        Expr::UnaryOp(_, a) | Expr::Paren(a) | Expr::FieldAccess(a, _) | Expr::GlobAccess(a) => {
            check_expr(target, a, ctx, errors);
        }
        Expr::MethodCall(inner, method, args) => {
            // Runtime shape for a skill call is exactly
            // `skill.<namespace>.<method>(...)`; `skill.name` is an ordinary
            // field access and a local named `skill` does not shadow a call.
            let is_skill_call = matches!(
                &inner.node,
                Expr::FieldAccess(receiver, _)
                    if matches!(&receiver.node, Expr::Ident(prefix) if prefix == "skill")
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
                target.reject_llm(errors, "skill", expr.span);
            } else if let Some(capability) = capability {
                if !is_pure_builtin(&capability) {
                    target.reject_capability(errors, &capability, expr.span);
                }
            } else if method.node == "send" {
                if let Expr::Ident(pool_name) = &inner.node {
                    if ctx.pool_names.contains(pool_name) && !target.is_condition() {
                        target.reject_pool(errors, pool_name, expr.span);
                    }
                }
            }
            if !(is_skill_call && target.is_condition()) {
                check_expr(target, inner, ctx, errors);
            }
            check_call_args(target, args, ctx, errors);
        }
        Expr::Constructor(c) => {
            check_call_args(target, &c.args, ctx, errors);
        }
        Expr::ArrayLit(elems) => {
            for e in elems {
                check_expr(target, e, ctx, errors);
            }
        }
        Expr::Template(parts) => {
            for part in parts {
                match &part.node {
                    TemplatePart::Interp(inner) | TemplatePart::RawInterp(inner) => {
                        check_expr(target, inner, ctx, errors);
                    }
                    _ => {}
                }
            }
        }
        Expr::Find(f) => {
            target.reject_llm(errors, "find", expr.span);
            if let FindKind::ByAlias(inner) = &f.kind {
                check_expr(target, inner, ctx, errors);
            }
        }
        Expr::Exec(inner) => {
            target.reject_llm(errors, "exec", expr.span);
            check_expr(target, inner, ctx, errors);
        }
        Expr::Command(command) => {
            target.reject_llm(errors, "command", expr.span);
            check_expr(target, &command.cmd, ctx, errors);
            if let Some(working_dir) = &command.working_dir {
                check_expr(target, working_dir, ctx, errors);
            }
            if let Some(env) = &command.env {
                for entry in env {
                    check_expr(target, &entry.node.value, ctx, errors);
                }
            }
        }
        Expr::CommandMethod(method, args) => {
            let capability = format!("command.{}", method.node);
            if ctx.registry.resolve(&capability).is_some() {
                if !is_pure_builtin(&capability) {
                    target.reject_capability(errors, &capability, expr.span);
                }
            } else {
                target.reject_llm(errors, "command", expr.span);
            }
            check_call_args(target, args, ctx, errors);
        }
        Expr::SessionMethod(_, args) => {
            target.reject_llm(errors, "session", expr.span);
            check_call_args(target, args, ctx, errors);
        }
        Expr::Session(session) => {
            target.reject_llm(errors, "session", expr.span);
            check_expr(target, &session.name, ctx, errors);
            if let Some(agent) = &session.agent {
                check_expr(target, agent, ctx, errors);
            }
            if let Some(prompt) = &session.prompt {
                check_expr(target, prompt, ctx, errors);
            }
            if let Some(tools) = &session.tools {
                check_expr(target, tools, ctx, errors);
            }
            if let Some(budget) = &session.budget {
                check_expr(target, budget, ctx, errors);
            }
            for hook in [&session.on_progress, &session.on_complete]
                .into_iter()
                .flatten()
            {
                check_call_args(target, &hook.node.args, ctx, errors);
            }
            if let Some(isolate) = &session.isolate {
                check_expr(target, &isolate.branch, ctx, errors);
            }
        }
        // Leaves: literals and type access are always pure. In a transition
        // condition `skill` and pool names are forbidden here; every other
        // name is the resolution checker's job.
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::TypeAccess(_, _) => {}
        Expr::Ident(name) => {
            if target.is_condition() {
                if name == "skill" {
                    target.reject_llm(errors, "skill", expr.span);
                } else if ctx.pool_names.contains(name) {
                    target.reject_pool(errors, name, expr.span);
                }
            }
        }
    }
}
