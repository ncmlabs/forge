use crate::ast::*;
use crate::config::ForgeConfig;
use crate::runtime::skill_registry::SkillRegistry;

#[derive(Debug, Clone)]
pub struct OpEstimate {
    pub kind: &'static str,
    pub location: String,
    pub estimated_tokens_in: u64,
    pub estimated_tokens_out: u64,
    pub estimated_cost_usd: f32,
}

/// A side effect the program performs when it runs: a `command`, `exec`, HTTP
/// call, `file.write`, `session` or agent `spawn` (#477). `location` is the
/// declaration the site sits in, the same context string operations use.
#[derive(Debug, Clone)]
pub struct EffectSite {
    pub kind: &'static str,
    pub location: String,
}

#[derive(Debug, Clone)]
pub struct CostEstimate {
    pub operations: Vec<OpEstimate>,
    /// Effect sites in walk order. An effect costs no tokens, so it never
    /// appears in `operations`.
    pub effects: Vec<EffectSite>,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_cost_usd: f32,
}

impl std::fmt::Display for CostEstimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.operations.is_empty() {
            return writeln!(f, "No LLM operations found.");
        }

        writeln!(
            f,
            "{:<12} {:<30} {:>10} {:>10} {:>10}",
            "Operation", "Location", "Tokens In", "Tokens Out", "Est. Cost"
        )?;
        writeln!(f, "{}", "-".repeat(76))?;

        for op in &self.operations {
            writeln!(
                f,
                "{:<12} {:<30} {:>10} {:>10} {:>10.4}",
                op.kind,
                op.location,
                op.estimated_tokens_in,
                op.estimated_tokens_out,
                op.estimated_cost_usd
            )?;
        }

        writeln!(f, "{}", "-".repeat(76))?;
        writeln!(
            f,
            "{:<12} {:<30} {:>10} {:>10} {:>10.4}",
            "Total", "", self.total_tokens_in, self.total_tokens_out, self.total_cost_usd
        )?;
        Ok(())
    }
}

struct CostWalker<'a> {
    operations: Vec<OpEstimate>,
    effects: Vec<EffectSite>,
    cost_per_1k_in: f32,
    cost_per_1k_out: f32,
    skills: Option<&'a SkillRegistry>,
}

impl<'a> CostWalker<'a> {
    fn new(config: &ForgeConfig, skills: Option<&'a SkillRegistry>) -> Self {
        let default_provider = config.providers.get(&config.llm.default);
        let (cost_in, cost_out) = default_provider
            .and_then(|p| p.capabilities.as_ref())
            .map(|c| {
                (
                    c.cost_per_1k_input.unwrap_or(0.003),
                    c.cost_per_1k_output.unwrap_or(0.015),
                )
            })
            .unwrap_or((0.003, 0.015));

        Self {
            operations: Vec::new(),
            effects: Vec::new(),
            cost_per_1k_in: cost_in,
            cost_per_1k_out: cost_out,
            skills,
        }
    }

    /// Record one effect site. Sites are facts, not estimates: a loop body
    /// holds one site, not one per estimated iteration.
    fn add_effect(&mut self, kind: &'static str, location: &str) {
        self.effects.push(EffectSite {
            kind,
            location: location.to_string(),
        });
    }

    fn add_op(&mut self, kind: &'static str, location: String, tokens_in: u64, tokens_out: u64) {
        let cost = (tokens_in as f32 * self.cost_per_1k_in
            + tokens_out as f32 * self.cost_per_1k_out)
            / 1000.0;
        self.add_explicit_cost(kind, location, tokens_in, tokens_out, cost);
    }

    fn add_explicit_cost(
        &mut self,
        kind: &'static str,
        location: String,
        tokens_in: u64,
        tokens_out: u64,
        cost: f32,
    ) {
        self.operations.push(OpEstimate {
            kind,
            location,
            estimated_tokens_in: tokens_in,
            estimated_tokens_out: tokens_out,
            estimated_cost_usd: cost,
        });
    }

    fn walk_program(&mut self, program: &Program) {
        for_each_stmt_body(program, |body| match body {
            StatementBody::Task(task, stmts) | StatementBody::TaskIfFails(task, stmts) => {
                self.walk_stmts(stmts, &format!("task {}", task.name.node), 1);
            }
            StatementBody::TaskIs(task, expr) => {
                self.walk_expr(expr, &format!("task {}", task.name.node), 1);
            }
            StatementBody::Pure(_) => {} // pure declarations cannot call a model or perform effects
            StatementBody::FlowStage(flow, stage) => {
                let ctx = format!("flow {}.{}", flow.name.node, stage.node.name.node);
                self.walk_stmts(&stage.node.body, &ctx, 1);
            }
            StatementBody::AgentHandler(agent, handler) => {
                let ctx = format!("agent {}.on {}", agent.name.node, handler.node.event.node);
                for req in &handler.node.requires {
                    self.walk_expr(&req.node.condition, &format!("{ctx} requires"), 1);
                    if let Some(policy) = &req.node.on_fail {
                        if let FailPolicy::Give(expr) = &policy.node {
                            self.walk_expr(expr, &format!("{ctx} requires on fail"), 1);
                        }
                    }
                }
                self.walk_stmts(&handler.node.body, &ctx, 1);
            }
            StatementBody::AgentStuck(agent, stmts) => {
                let ctx = format!("agent {}.if stuck", agent.name.node);
                self.walk_stmts(stmts, &ctx, 1);
            }
            StatementBody::Endpoint(ep) => {
                self.walk_stmts(&ep.body, &format!("endpoint {}", ep.name.node), 1);
            }
            StatementBody::FnMain(main) => {
                self.walk_stmts(&main.body, "fn main", 1);
            }
        });

        // Subscription filters are evaluated by the agent for each matching
        // event, so a model call or effect inside one is a real site.
        for item in &program.items {
            if let TopLevel::Agent(agent) = &item.node {
                for subscription in &agent.subscriptions {
                    if let Some(filter) = &subscription.node.filter {
                        let ctx = format!(
                            "agent {}.subscribe {} where",
                            agent.name.node, subscription.node.event_name.node
                        );
                        self.walk_expr(filter, &ctx, 1);
                    }
                }
            }
        }
    }

    fn walk_stmts(&mut self, stmts: &[Spanned<Stmt>], context: &str, multiplier: u64) {
        for stmt in stmts {
            self.walk_stmt(stmt, context, multiplier);
        }
    }

    fn walk_stmt(&mut self, stmt: &Spanned<Stmt>, context: &str, multiplier: u64) {
        match &stmt.node {
            Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
                self.walk_expr(expr, context, multiplier);
            }
            Stmt::Give(expr, metas) => {
                self.walk_expr(expr, context, multiplier);
                for meta in metas {
                    self.walk_expr(&meta.node.value, context, multiplier);
                }
            }
            Stmt::When(when) => {
                for clause in &when.clauses {
                    self.walk_stmt(&clause.node.body, context, multiplier);
                }
                if let Some(else_clause) = &when.else_body {
                    self.walk_stmt(&else_clause.node.body, context, multiplier);
                }
            }
            Stmt::Match(m) => {
                self.walk_expr(&m.subject, context, multiplier);
                for arm in &m.arms {
                    self.walk_stmt(&arm.node.body, context, multiplier);
                }
            }
            Stmt::IfElse(ie) => {
                self.walk_expr(&ie.condition, context, multiplier);
                self.walk_stmts(&ie.then_body, context, multiplier);
                for (cond, body) in &ie.else_ifs {
                    self.walk_expr(cond, context, multiplier);
                    self.walk_stmts(body, context, multiplier);
                }
                if let Some(body) = &ie.else_body {
                    self.walk_stmts(body, context, multiplier);
                }
            }
            Stmt::For(f) => {
                self.walk_expr(&f.iterable, context, multiplier);
                // Heuristic: assume 5 iterations
                self.walk_stmts(&f.body, context, multiplier * 5);
            }
            Stmt::Forward(a, b) => {
                self.walk_expr(a, context, multiplier);
                self.walk_expr(b, context, multiplier);
            }
            Stmt::Emit(_, args) => {
                for arg in args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Stmt::Spawn(spawn) => {
                // spawn has zero token cost (no LLM call) but starts an agent
                self.add_effect("spawn", context);
                if let Some(alias) = &spawn.alias {
                    self.walk_expr(alias, context, multiplier);
                }
                for option in &spawn.options {
                    match &option.node {
                        SpawnOption::ConfidenceCap(expr) | SpawnOption::KnowledgeFilter(expr) => {
                            self.walk_expr(expr, context, multiplier)
                        }
                        SpawnOption::MemoryInit(_, expr) => {
                            self.walk_expr(expr, context, multiplier)
                        }
                        SpawnOption::Isolate(config) => {
                            self.walk_expr(&config.branch, context, multiplier)
                        }
                    }
                }
            }
            Stmt::MemoryUpdate(_, index, value) => {
                if let Some(index) = index {
                    self.walk_expr(index, context, multiplier);
                }
                self.walk_expr(value, context, multiplier);
            }
            Stmt::StartTimer {
                context: timer_context,
                ..
            }
            | Stmt::CancelTimer {
                context: timer_context,
                ..
            } => {
                if let Some(expr) = timer_context {
                    self.walk_expr(expr, context, multiplier);
                }
            }
            Stmt::Learn(source, category) => {
                match &source.node {
                    LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                        self.walk_expr(expr, context, multiplier)
                    }
                    LearnSource::FromInteraction(args) => {
                        for arg in args {
                            self.walk_expr(&arg.node.value, context, multiplier);
                        }
                    }
                }
                if let Some(category) = category {
                    self.walk_expr(category, context, multiplier);
                }
            }
            Stmt::Retire(retire) => {
                if let Some(target) = &retire.target {
                    self.walk_expr(target, context, multiplier);
                }
                if let Some(export) = &retire.knowledge_export {
                    self.walk_expr(export, context, multiplier);
                }
            }
            // These carry a bare name (state, timer, escalation target), never an
            // expression — so there is nothing to walk. Listed explicitly, with
            // no catch-all arm, so a new `Stmt` variant is a compile error here
            // instead of a silent hole in the plan (#477).
            Stmt::Escalate(_) | Stmt::TransitionTo(_) | Stmt::ResetTimer(_) => {}
        }
    }

    fn walk_expr(&mut self, expr: &Spanned<Expr>, context: &str, multiplier: u64) {
        match &expr.node {
            Expr::Reason(reason) => {
                let tokens_in = estimate_prompt_tokens(&reason.prompt) * multiplier;
                let tokens_out = 1000 * multiplier;
                self.add_op("reason", context.to_string(), tokens_in, tokens_out);
                self.walk_expr(&reason.prompt, context, multiplier);
            }
            Expr::Classify(cls) => {
                let tokens_in = estimate_prompt_tokens(&cls.input) * multiplier;
                let tokens_out = 50 * multiplier;
                self.add_op("classify", context.to_string(), tokens_in, tokens_out);
                self.walk_expr(&cls.input, context, multiplier);
            }
            Expr::Search(inner) => {
                let tokens_in = estimate_prompt_tokens(inner) * multiplier;
                let tokens_out = 200 * multiplier;
                self.add_op("search", context.to_string(), tokens_in, tokens_out);
                self.walk_expr(inner, context, multiplier);
            }
            Expr::Recall(inner) => {
                self.walk_expr(inner, context, multiplier);
            }
            Expr::Exec(inner) => {
                // exec has zero token cost (direct CLI, no LLM)
                self.add_effect("exec", context);
                self.walk_expr(inner, context, multiplier);
            }
            Expr::Command(command) => {
                // command has zero token cost (direct CLI, no LLM)
                self.add_effect("command", context);
                self.walk_expr(&command.cmd, context, multiplier);
                if let Some(dir) = &command.working_dir {
                    self.walk_expr(dir, context, multiplier);
                }
                if let Some(env) = &command.env {
                    for entry in env {
                        self.walk_expr(&entry.node.value, context, multiplier);
                    }
                }
            }
            Expr::CommandMethod(_, args) => {
                self.add_effect("command", context);
                for arg in args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Expr::SessionMethod(_, args) => {
                // a session handle method drives an already-running session
                self.add_effect("session", context);
                for arg in args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Expr::Session(session) => {
                self.add_effect("session", context);
                self.walk_expr(&session.name, context, multiplier);
                if let Some(ref agent) = session.agent {
                    self.walk_expr(agent, context, multiplier);
                }
                if let Some(ref prompt) = session.prompt {
                    self.walk_expr(prompt, context, multiplier);
                }
                if let Some(ref tools) = session.tools {
                    self.walk_expr(tools, context, multiplier);
                }
                if let Some(ref budget) = session.budget {
                    self.walk_expr(budget, context, multiplier);
                    if let Expr::NumberLit(amount) = &budget.node {
                        self.add_explicit_cost(
                            "session",
                            context.to_string(),
                            0,
                            0,
                            *amount as f32 * multiplier as f32,
                        );
                    }
                }
                if let Some(ref hook) = session.on_progress {
                    for arg in &hook.node.args {
                        self.walk_expr(&arg.node.value, context, multiplier);
                    }
                }
                if let Some(ref hook) = session.on_complete {
                    for arg in &hook.node.args {
                        self.walk_expr(&arg.node.value, context, multiplier);
                    }
                }
                if let Some(ref isolate) = session.isolate {
                    self.walk_expr(&isolate.branch, context, multiplier);
                }
            }
            Expr::TryOr(a, b) => {
                self.walk_expr(a, context, multiplier);
                self.walk_expr(b, context, multiplier);
            }
            Expr::Compose(parts) => {
                for p in parts {
                    self.walk_expr(p, context, multiplier);
                }
            }
            Expr::FanOut(parts) => {
                for p in parts {
                    self.walk_expr(p, context, multiplier);
                }
            }
            Expr::BinOp(..) => {
                crate::ast::walk_binop_operands(expr, &mut |child| {
                    self.walk_expr(child, context, multiplier);
                });
            }
            Expr::UnaryOp(_, a) => {
                self.walk_expr(a, context, multiplier);
            }
            Expr::Call(c) => {
                for arg in &c.args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Expr::Constructor(c) => {
                for arg in &c.args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) => {
                self.walk_expr(inner, context, multiplier);
            }
            Expr::Index(a, b) => {
                self.walk_expr(a, context, multiplier);
                self.walk_expr(b, context, multiplier);
            }
            Expr::MethodCall(inner, method, args) => {
                // `file.write` and `web.fetch`/`web.post` are effects; every
                // other namespace method is not (yet) one.
                if let Expr::Ident(ns) = &inner.node {
                    match (ns.as_str(), method.node.as_str()) {
                        ("file", "write") => self.add_effect("file.write", context),
                        ("web", "fetch") | ("web", "post") => self.add_effect("http", context),
                        _ => {}
                    }
                }
                // Runtime shape for a skill call: `skill.<namespace>.<method>(...)`.
                if let Expr::FieldAccess(receiver, namespace) = &inner.node {
                    if matches!(&receiver.node, Expr::Ident(prefix) if prefix == "skill") {
                        let skill = self
                            .skills
                            .and_then(|registry| registry.get(&namespace.node));
                        if skill.is_some_and(|skill| {
                            skill.deterministic_executor(&method.node).is_some()
                        }) {
                            self.add_effect("skill", context);
                        } else {
                            let instructions = skill
                                .map(|skill| skill.instructions.len() as u64 / 4)
                                .unwrap_or(500);
                            let args_tokens: u64 = args
                                .iter()
                                .map(|arg| estimate_prompt_tokens(&arg.node.value))
                                .sum();
                            self.add_op(
                                "skill",
                                context.to_string(),
                                (instructions + args_tokens) * multiplier,
                                1000 * multiplier,
                            );
                        }
                    }
                }
                self.walk_expr(inner, context, multiplier);
                for arg in args {
                    self.walk_expr(&arg.node.value, context, multiplier);
                }
            }
            Expr::Paren(inner) => {
                self.walk_expr(inner, context, multiplier);
            }
            Expr::ArrayLit(elems) => {
                for e in elems {
                    self.walk_expr(e, context, multiplier);
                }
            }
            Expr::Template(parts) => {
                for part in parts {
                    match &part.node {
                        TemplatePart::Interp(inner) | TemplatePart::RawInterp(inner) => {
                            self.walk_expr(inner, context, multiplier);
                        }
                        _ => {}
                    }
                }
            }
            Expr::Find(find) => {
                if let FindKind::ByAlias(inner) = &find.kind {
                    self.walk_expr(inner, context, multiplier);
                }
            }
            _ => {}
        }
    }
}

fn estimate_prompt_tokens(expr: &Spanned<Expr>) -> u64 {
    match &expr.node {
        Expr::Template(parts) => {
            let char_count: usize = parts
                .iter()
                .map(|p| match &p.node {
                    TemplatePart::Text(s) => s.len(),
                    TemplatePart::Interp(_) | TemplatePart::RawInterp(_) => 50, // assume ~50 chars for interpolated values
                })
                .sum();
            // ~4 chars per token
            (char_count as u64 / 4).max(10)
        }
        _ => 500, // default for dynamic expressions
    }
}

pub fn estimate(
    program: &Program,
    config: &ForgeConfig,
    skills: Option<&SkillRegistry>,
) -> CostEstimate {
    let mut walker = CostWalker::new(config, skills);
    walker.walk_program(program);

    let total_in: u64 = walker
        .operations
        .iter()
        .map(|o| o.estimated_tokens_in)
        .sum();
    let total_out: u64 = walker
        .operations
        .iter()
        .map(|o| o.estimated_tokens_out)
        .sum();
    let total_cost: f32 = walker.operations.iter().map(|o| o.estimated_cost_usd).sum();

    CostEstimate {
        operations: walker.operations,
        effects: walker.effects,
        total_tokens_in: total_in,
        total_tokens_out: total_out,
        total_cost_usd: total_cost,
    }
}

#[cfg(test)]
mod tests {
    use crate::config::ForgeConfig;
    use crate::parser::parse;

    #[test]
    fn session_budget_literal_adds_explicit_cost() {
        let program =
            parse("task t\n  gives Text\n  do\n    result = session \"review\" prompt \"check\" budget 2.5\n    give result\n")
                .unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        assert!(
            estimate.operations.iter().any(
                |op| op.kind == "session" && (op.estimated_cost_usd - 2.5).abs() < f32::EPSILON
            ),
            "expected explicit session budget cost, got {:?}",
            estimate.operations
        );
    }

    #[test]
    fn session_without_budget_does_not_invent_cost() {
        let program =
            parse("task t\n  gives Text\n  do\n    result = session \"review\" prompt \"check\"\n    give result\n")
                .unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        assert!(
            estimate.operations.iter().all(|op| op.kind != "session"),
            "session without explicit budget should not create a synthetic cost: {:?}",
            estimate.operations
        );
    }

    #[test]
    fn task_if_fails_block_is_counted() {
        let program = parse(
            "task t\n  gives Text\n  do\n    say \"ok\"\n    give \"ok\"\n  if fails\n    result = reason \"recover\"\n    give result\n",
        )
        .unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        assert!(
            estimate
                .operations
                .iter()
                .any(|op| op.kind == "reason" && op.location == "task t"),
            "expected the if fails reason operation, got {:?}",
            estimate.operations
        );
    }

    /// Effect sites for `source`, with the guarantee that an effect alone adds
    /// no operation and no tokens (issue #477: effects are not LLM ops).
    fn effect_sites(source: &str) -> Vec<(&'static str, String)> {
        let program = parse(source).unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        assert!(
            estimate.operations.is_empty(),
            "effects must not add operations: {:?}",
            estimate.operations
        );
        assert_eq!(
            (estimate.total_tokens_in, estimate.total_tokens_out),
            (0, 0),
            "effects must not change token totals"
        );
        estimate
            .effects
            .iter()
            .map(|e| (e.kind, e.location.clone()))
            .collect()
    }

    #[test]
    fn exec_is_an_effect_site() {
        assert_eq!(
            effect_sites("fn main\n  out = exec \"ls\"\n"),
            vec![("exec", "fn main".to_string())]
        );
    }

    #[test]
    fn command_is_an_effect_site() {
        assert_eq!(
            effect_sites("task t\n  gives Text\n  do\n    result = command \"echo hi\"\n    give result.stdout\n"),
            vec![("command", "task t".to_string())]
        );
    }

    #[test]
    fn session_is_an_effect_site() {
        assert_eq!(
            effect_sites("fn main\n  result = session \"review\" prompt \"check\"\n"),
            vec![("session", "fn main".to_string())]
        );
    }

    #[test]
    fn spawn_is_an_effect_site() {
        assert_eq!(
            effect_sites("fn main\n  spawn Worker as \"w\"\n"),
            vec![("spawn", "fn main".to_string())]
        );
    }

    /// The runtime evaluates the alias and every spawn option, so an `exec`
    /// hidden in one of them is a real effect site (issue #477 review).
    #[test]
    fn spawn_walks_its_alias_and_options() {
        assert_eq!(
            effect_sites(
                r#"agent W
  on start
    say "up"

fn main
  spawn W as "w-{exec "touch alias"}"
      with confidence_cap: exec "touch cap"
      with memory note: exec "touch mem"
      isolate worktree "b-{exec "touch iso"}"
"#
            ),
            vec![
                ("spawn", "fn main".to_string()),
                ("exec", "fn main".to_string()),
                ("exec", "fn main".to_string()),
                ("exec", "fn main".to_string()),
                ("exec", "fn main".to_string()),
            ]
        );
    }

    #[test]
    fn memory_update_walks_its_value() {
        assert_eq!(
            effect_sites(
                "agent A\n  memory\n    log: Text\n  on tick\n    memory.log = exec \"touch mem\"\n"
            ),
            vec![("exec", "agent A.on tick".to_string())]
        );
    }

    #[test]
    fn start_timer_walks_its_context() {
        assert_eq!(
            effect_sites("agent A\n  timer t: 5m\n  on tick\n    start t for exec \"touch t1\"\n"),
            vec![("exec", "agent A.on tick".to_string())]
        );
    }

    #[test]
    fn cancel_timer_walks_its_context() {
        assert_eq!(
            effect_sites("agent A\n  timer t: 5m\n  on tick\n    cancel t for exec \"touch t2\"\n"),
            vec![("exec", "agent A.on tick".to_string())]
        );
    }

    #[test]
    fn retire_walks_its_target_and_export() {
        assert_eq!(
            effect_sites(
                r#"agent A
  on tick
    retire "t-{exec "touch r"}"
      with knowledge export: "e-{exec "touch r2"}"
"#
            ),
            vec![
                ("exec", "agent A.on tick".to_string()),
                ("exec", "agent A.on tick".to_string()),
            ]
        );
    }

    #[test]
    fn learn_walks_its_source_and_category() {
        assert_eq!(
            effect_sites(
                r#"agent A
  on tick
    learn "f-{exec "touch l"}" category: "c-{exec "touch l2"}"
"#
            ),
            vec![
                ("exec", "agent A.on tick".to_string()),
                ("exec", "agent A.on tick".to_string()),
            ]
        );
    }

    #[test]
    fn file_write_is_an_effect_site() {
        assert_eq!(
            effect_sites("fn main\n  file.write(\"x\", \"y\")\n"),
            vec![("file.write", "fn main".to_string())]
        );
    }

    #[test]
    fn web_fetch_is_an_http_effect_site() {
        assert_eq!(
            effect_sites("fn main\n  body = web.fetch(\"http://example.com\")\n"),
            vec![("http", "fn main".to_string())]
        );
    }

    fn operation_sites(source: &str) -> Vec<(&'static str, String)> {
        let program = parse(source).unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        estimate
            .operations
            .iter()
            .map(|op| (op.kind, op.location.clone()))
            .collect()
    }

    fn effect_sites_allow_ops(source: &str) -> Vec<(&'static str, String)> {
        let program = parse(source).unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        estimate
            .effects
            .iter()
            .map(|effect| (effect.kind, effect.location.clone()))
            .collect()
    }

    fn assert_not_counted(source: &str) {
        let program = parse(source).unwrap();
        let estimate =
            crate::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
        assert!(
            estimate.operations.is_empty(),
            "unexpected operations: {:?}",
            estimate.operations
        );
        assert!(
            estimate.effects.is_empty(),
            "unexpected effects: {:?}",
            estimate.effects
        );
    }

    #[test]
    fn handler_requires_condition_is_counted_with_location() {
        let source = r#"agent w
  on ask(q: Text)
    requires reason "is {q} fine?" != "" and exec "guard" == "" on fail: crash
    give q
"#;
        assert_eq!(
            operation_sites(source),
            vec![("reason", "agent w.on ask requires".to_string())]
        );
        assert_eq!(
            effect_sites_allow_ops(source),
            vec![("exec", "agent w.on ask requires".to_string())]
        );
    }

    #[test]
    fn handler_on_fail_give_expression_is_counted_with_location() {
        let source = r#"agent w
  on ask(q: Text)
    requires q != "" on fail: give reason "why {q}"
    requires q != "x" on fail: give exec "fallback"
    give q
"#;
        assert_eq!(
            operation_sites(source),
            vec![("reason", "agent w.on ask requires on fail".to_string())]
        );
        assert_eq!(
            effect_sites_allow_ops(source),
            vec![("exec", "agent w.on ask requires on fail".to_string())]
        );
    }

    #[test]
    fn agent_if_stuck_body_is_counted_with_location() {
        let source = r#"agent w
  on start
    say "ok"
  if stuck for 3 turns
    result = reason "recover"
    exec "recover"
"#;
        assert_eq!(
            operation_sites(source),
            vec![("reason", "agent w.if stuck".to_string())]
        );
        assert_eq!(
            effect_sites_allow_ops(source),
            vec![("exec", "agent w.if stuck".to_string())]
        );
    }

    #[test]
    fn subscription_filter_is_counted_with_location() {
        let source = r#"event Tick
  n: Number

agent w
  subscribe Tick where reason "keep?" == "yes"
  on Tick(n: Number)
    say "ok"
"#;
        assert_eq!(
            operation_sites(source),
            vec![("reason", "agent w.subscribe Tick where".to_string())]
        );
    }

    /// Every AST place that holds a statement body or an expression, and
    /// whether it can ask a model or perform an effect:
    ///
    /// Statement bodies (`StatementBody`): task `do`, task `if fails`,
    /// task `is`, flow stages, agent handlers, agent `if stuck`, endpoints
    /// and `fn main` are counted. `pure` is skipped by language rule: it
    /// cannot call a model or perform an effect.
    ///
    /// Handler `requires` conditions and `on fail: give` expressions are
    /// counted (runtime evaluates both).
    ///
    /// Other declaration expression slots:
    /// - `agent subscribe ... where` filter: counted (the agent evaluates it
    ///   for each event).
    /// - `states ... when` transition condition: not counted; `E048` forbids
    ///   model calls and effects there and the runtime never calls a model.
    /// - `knowledge store` / `project_id`: not counted; the runtime reads
    ///   literal template text and never evaluates an expression.
    /// - `schedule prompt`: not counted; the wake service extracts literal
    ///   template text and ignores interpolation.
    /// - `import ... from`: not counted; the source is a package path literal,
    ///   not an evaluated expression.
    /// - `system` wiring: not counted; runtime wiring accepts only aliases
    ///   and compose chains, never model or effect expressions.
    /// - `pool`: no expression or body slots; workers, count, strategy,
    ///   timeout and `fallback` are names, numbers and enums.
    /// - `warden`: no expression or body slots; manages, policies, retries
    ///   and responses are names, enums and durations.
    /// - `skill`: `use`/`allows` hold static names/patterns, not expressions;
    ///   skill calls are ordinary method-call expressions in walked bodies
    ///   and their argument expressions are walked. A model-run skill call is
    ///   counted as a `skill` operation; a deterministic one as a `skill`
    ///   effect.
    #[test]
    fn every_statement_body_and_model_expression_slot_is_accounted_for() {
        let counted_bodies = [
            (
                "task do",
                "task t\n  gives Text\n  do\n    exec \"task-do\"\n",
                vec![("exec", "task t")],
            ),
            (
                "task if fails",
                "task t\n  gives Text\n  do\n    give \"ok\"\n  if fails\n    exec \"task-if-fails\"\n",
                vec![("exec", "task t")],
            ),
            (
                "task is",
                "task t\n  gives Text\n  is exec \"task-is\"\n",
                vec![("exec", "task t")],
            ),
            (
                "flow stage",
                "flow f\n  stage s\n    exec \"flow\"\n",
                vec![("exec", "flow f.s")],
            ),
            (
                "agent handler",
                "agent a\n  on start\n    exec \"handler\"\n",
                vec![("exec", "agent a.on start")],
            ),
            (
                "agent if stuck",
                "agent a\n  on start\n    say \"ok\"\n  if stuck\n    exec \"stuck\"\n",
                vec![("exec", "agent a.if stuck")],
            ),
            (
                "endpoint",
                "endpoint e()\n  exec \"endpoint\"\n",
                vec![("exec", "endpoint e")],
            ),
            (
                "fn main",
                "fn main\n  exec \"main\"\n",
                vec![("exec", "fn main")],
            ),
        ];
        for (name, source, expected) in counted_bodies {
            let expected = expected
                .into_iter()
                .map(|(kind, location)| (kind, location.to_string()))
                .collect::<Vec<_>>();
            assert_eq!(
                effect_sites_allow_ops(source),
                expected,
                "statement body `{name}` must be counted"
            );
        }

        // `pure` is the one statement body that cannot ask a model or make an effect.
        assert!(
            effect_sites_allow_ops("pure p\n  gives Text\n  do\n    give exec \"pure\"\n")
                .is_empty()
        );

        assert_eq!(
            operation_sites(
                "agent a\n  on start\n    say skill.github.create_pr(reason \"title\", \"b\", \"t\", \"body\")\n"
            ),
            vec![
                ("skill", "agent a.on start".to_string()),
                ("reason", "agent a.on start".to_string()),
            ],
            "an unloaded model skill call and its arguments are counted"
        );

        assert_not_counted("states Phase\n  idle -> busy when reason \"go\" == \"go\"\n");
        assert_not_counted(
            "agent w\n  knowledge store: \"path\"\n    project_id: reason \"project\"\n  on start\n    say \"ok\"\n",
        );
        assert_not_counted(
            "agent w\n  schedule tick\n    when: every 1h\n    mode: spawn\n    prompt: \"hello {reason q}\"\n  on tick(prompt: Text)\n    say prompt\n",
        );
        assert_not_counted("import knowledge from \"{reason q}\" as pkg\nfn main\n  say \"ok\"\n");
        assert_not_counted(
            "task Worker\n  gives Text\n  do\n    give \"ok\"\n\npool p\n  workers: Worker * 2\n  strategy: all\n  timeout: 30s\n  fallback: Worker\n",
        );
        assert_not_counted(
            "task Worker\n  gives Text\n  do\n    give \"ok\"\n\nwarden wd\n  manages [Worker]\n  on crash: restart, self\n  max_retries 2 per 1h then escalate\n",
        );
        assert_not_counted(
            "task Worker\n  gives Text\n  do\n    give \"ok\"\n\nsystem s\n  use\n    a: Worker\n  a >> a\n",
        );
    }
}
