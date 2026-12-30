// FORGE command gate checker — issue #484 / #577
// A `command`/`exec` result is an unchecked claim about the outside world:
// until the program dispatches it, no oracle may decide in its place.

use std::collections::{HashMap, HashSet};

use crate::ast::{
    BinOp, CallArg, Expr, FailPolicy, FindKind, ForLoop, IfElseBlock, LearnSource, MatchBlock,
    Param, Pattern, Program, Span, Spanned, SpawnOption, SpawnStmt, Stmt, TaskBody, TemplatePart,
    TopLevel, UnaryOp, WhenBlock,
};
use crate::diagnostic::Diagnostic;

type Site = (usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum TokenKind {
    Current,
    Historical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Token {
    kind: TokenKind,
    site: Site,
}

impl Token {
    fn current(site: Site) -> Self {
        Self {
            kind: TokenKind::Current,
            site,
        }
    }

    fn historical(site: Site) -> Self {
        Self {
            kind: TokenKind::Historical,
            site,
        }
    }

    fn is_current(self) -> bool {
        self.kind == TokenKind::Current
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginKind {
    /// Foreground `command`: exposes `.success` / `.exit_code`.
    CommandRecord,
    /// `exec`: returns `Text`; only confidence dispatch clears it.
    Exec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OriginInfo {
    kind: OriginKind,
    line: usize,
    column: usize,
    /// First variable any value containing this token was bound to.
    bound_name: Option<String>,
    /// Variable that directly bound the foreground command/exec expression.
    direct_name: Option<String>,
}

/// Abstract value: pending tokens and the token of a direct syntactic binding
/// are independent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AbstractValue {
    pending: HashSet<Token>,
    direct: Option<Token>,
}

impl AbstractValue {
    fn from_token(token: Token) -> Self {
        Self {
            pending: [token].into_iter().collect(),
            direct: Some(token),
        }
    }

    #[cfg(test)]
    fn with_parts(pending: HashSet<Token>, direct: Option<Token>) -> Self {
        Self { pending, direct }
    }

    fn ordinary_assignment(&self) -> Self {
        Self {
            pending: self.pending.clone(),
            direct: None,
        }
    }
}

type LoopCacheKey = Vec<(String, Option<AbstractValue>)>;

/// One flat map of visible names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    bindings: HashMap<String, AbstractValue>,
}

impl State {
    #[cfg(test)]
    fn from_bindings(bindings: HashMap<String, AbstractValue>) -> Self {
        Self { bindings }
    }
}

// ── Public API ──────────────────────────────────────────────────

pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let source = std::fs::read_to_string(file).ok();
    check_with_source(program, file, source.as_deref())
}

fn check_with_source(program: &Program, file: &str, source: Option<&str>) -> Vec<Diagnostic> {
    let mut checker = Checker {
        file,
        source,
        origins: HashMap::new(),
        diagnostics: Vec::new(),
        reported: HashSet::new(),
        suppress_diagnostics: false,
        active_flow_stage: None,
        try_snapshots: Vec::new(),
        loop_cache: HashMap::new(),
    };

    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                let params = param_names(&d.needs);
                match &d.body.node {
                    TaskBody::Do(stmts) => {
                        checker.check_root_body(stmts, &params);
                    }
                    TaskBody::Is(expr) => {
                        let mut state = initial_state(&params);
                        let value = checker.eval_expr(expr, &mut state);
                        checker.emit_sink_value(&value, expr.span);
                    }
                }
                if let Some(stmts) = &d.if_fails {
                    checker.check_root_body(stmts, &params);
                }
            }
            TopLevel::Pure(d) => checker.check_root_body(&d.body, &param_names(&d.needs)),
            TopLevel::Flow(d) => {
                let params = param_names(&d.needs);
                for stage in &d.stages {
                    let stage_span = stage.span;
                    let export_names = collect_stage_export_names(&stage.node.body);
                    let state = initial_state(&params);
                    let old_flow = checker.active_flow_stage.replace(FlowStageExports {
                        span: stage_span,
                        names: export_names.clone(),
                    });
                    let normal = checker.check_stmts(&stage.node.body, state);
                    checker.active_flow_stage = old_flow;
                    if let Some(state) = normal {
                        checker.emit_stage_exports(&state, stage_span, &export_names);
                    }
                }
            }
            TopLevel::Agent(d) => {
                for handler in &d.handlers {
                    let params = param_names(&handler.node.params);
                    let mut state = initial_state(&params);
                    for req in &handler.node.requires {
                        let _ = checker.eval_expr(&req.node.condition, &mut state);
                        if let Some(policy) = &req.node.on_fail {
                            if let FailPolicy::Give(expr) = &policy.node {
                                let mut fail_state = state.clone();
                                let value = checker.eval_expr(expr, &mut fail_state);
                                checker.emit_sink_value(&value, expr.span);
                            }
                        }
                    }
                    let _ = checker.check_stmts(&handler.node.body, state);
                }
                if let Some(stuck) = &d.stuck_policy {
                    checker.check_root_body(&stuck.node.body, &[]);
                }
            }
            TopLevel::Endpoint(d) => checker.check_root_body(&d.body, &param_names(&d.params)),
            TopLevel::FnMain(d) => checker.check_root_body(&d.body, &[]),
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::Contract(_)
            | TopLevel::System(_)
            | TopLevel::Event(_)
            | TopLevel::States(_)
            | TopLevel::TypeDef(_)
            | TopLevel::Import(_) => {}
        }
    }

    checker.diagnostics
}

fn param_names(params: &[Spanned<Param>]) -> Vec<String> {
    params.iter().map(|p| p.node.name.clone()).collect()
}

fn initial_state(params: &[String]) -> State {
    let mut bindings = HashMap::new();
    for name in params {
        bindings.insert(name.clone(), AbstractValue::default());
    }
    State { bindings }
}

// ── Checker state ───────────────────────────────────────────────

struct Checker<'a> {
    file: &'a str,
    source: Option<&'a str>,
    origins: HashMap<Site, OriginInfo>,
    diagnostics: Vec<Diagnostic>,
    reported: HashSet<(usize, usize, Token)>,
    suppress_diagnostics: bool,
    active_flow_stage: Option<FlowStageExports>,
    try_snapshots: Vec<Vec<State>>,
    loop_cache: HashMap<Site, Vec<(LoopCacheKey, State)>>,
}

#[derive(Clone)]
struct FlowStageExports {
    span: Span,
    names: HashSet<String>,
}

impl<'a> Checker<'a> {
    fn check_root_body(&mut self, stmts: &[Spanned<Stmt>], params: &[String]) {
        let state = initial_state(params);
        let _ = self.check_stmts(stmts, state);
    }

    // ── Statement transfer ──────────────────────────────────────

    fn check_stmts(&mut self, stmts: &[Spanned<Stmt>], mut state: State) -> Option<State> {
        for stmt in stmts {
            state = self.check_stmt(stmt, state)?;
        }
        Some(state)
    }

    fn check_stmt(&mut self, stmt: &Spanned<Stmt>, state: State) -> Option<State> {
        match &stmt.node {
            Stmt::Bind(name, expr) => {
                let mut state = state;
                let value = self.eval_expr(expr, &mut state);
                let direct = if is_direct_command_binding(expr) {
                    value.direct.filter(|token| token.is_current())
                } else {
                    None
                };
                let is_direct = direct.is_some();
                self.assign_binding(&mut state, &name.node, &value, direct, is_direct);
                Some(state)
            }
            Stmt::Give(expr, metas) => {
                let mut state = state;
                let value = self.eval_expr(expr, &mut state);
                self.emit_sink_value(&value, expr.span);
                for meta in metas {
                    let meta_value = self.eval_expr(&meta.node.value, &mut state);
                    self.emit_sink_value(&meta_value, meta.node.value.span);
                }
                if let Some(flow) = self.active_flow_stage.clone() {
                    self.emit_stage_exports(&state, flow.span, &flow.names);
                }
                None
            }
            Stmt::Say(expr) => {
                let mut state = state;
                let _ = self.eval_expr(expr, &mut state);
                Some(state)
            }
            Stmt::When(when) => self.check_when(when.as_ref(), state),
            Stmt::Escalate(_) => Some(state),
            Stmt::MemoryUpdate(_field, index, value) => {
                let mut state = state;
                if let Some(index_expr) = index {
                    let index_value = self.eval_expr(index_expr, &mut state);
                    self.emit_sink_value(&index_value, index_expr.span);
                }
                let value_value = self.eval_expr(value, &mut state);
                self.emit_sink_value(&value_value, value.span);
                Some(state)
            }
            Stmt::ExprStmt(expr) => {
                let mut state = state;
                let _ = self.eval_expr(expr, &mut state);
                Some(state)
            }
            Stmt::Emit(_name, args) => {
                let mut state = state;
                self.eval_args(args, &mut state, None);
                Some(state)
            }
            Stmt::TransitionTo(_) => Some(state),
            Stmt::StartTimer { name: _, context } => {
                let mut state = state;
                if let Some(expr) = context {
                    let _ = self.eval_expr(expr, &mut state);
                }
                Some(state)
            }
            Stmt::CancelTimer { name: _, context } => {
                let mut state = state;
                if let Some(expr) = context {
                    let _ = self.eval_expr(expr, &mut state);
                }
                Some(state)
            }
            Stmt::ResetTimer(_) => Some(state),
            Stmt::Forward(a, b) => {
                let mut state = state;
                let _ = self.eval_expr(a, &mut state);
                let _ = self.eval_expr(b, &mut state);
                Some(state)
            }
            Stmt::Learn(source, category) => {
                let mut state = state;
                match &source.node {
                    LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                        let _ = self.eval_expr(expr, &mut state);
                    }
                    LearnSource::FromInteraction(args) => {
                        for arg in args {
                            let _ = self.eval_expr(&arg.node.value, &mut state);
                        }
                    }
                }
                if let Some(expr) = category {
                    let _ = self.eval_expr(expr, &mut state);
                }
                Some(state)
            }
            Stmt::Match(m) => self.check_match(m.as_ref(), state),
            Stmt::IfElse(ie) => self.check_if(ie.as_ref(), state),
            Stmt::For(f) => self.check_for((stmt.span.start, stmt.span.end), f.as_ref(), state),
            Stmt::Spawn(spawn) => self.check_spawn(spawn.as_ref(), state),
            Stmt::Retire(retire) => {
                let mut state = state;
                if let Some(target) = &retire.as_ref().target {
                    let _ = self.eval_expr(target, &mut state);
                }
                if let Some(export) = &retire.as_ref().knowledge_export {
                    let _ = self.eval_expr(export, &mut state);
                }
                Some(state)
            }
        }
    }

    fn check_when(&mut self, when: &WhenBlock, mut false_state: State) -> Option<State> {
        let mut continuations = Vec::new();
        for clause in &when.clauses {
            let subject = &clause.node.predicate.node.subject.node;
            if let Some(token) = self.confidence_gate_token(subject, &false_state) {
                remove_token(&mut false_state, token);
            }
            let branch_state = false_state.clone();
            if let Some(cont) = self.check_stmt(&clause.node.body, branch_state) {
                continuations.push(cont);
            }
        }
        if let Some(else_clause) = &when.else_body {
            if let Some(cont) = self.check_stmt(&else_clause.node.body, false_state) {
                continuations.push(cont);
            }
        } else {
            continuations.push(false_state);
        }
        if continuations.is_empty() {
            None
        } else {
            Some(join_states(continuations))
        }
    }

    fn check_if(&mut self, ie: &IfElseBlock, mut false_state: State) -> Option<State> {
        let mut continuations = Vec::new();

        let token = self.gate_token_for_if_condition(&ie.condition, &false_state);
        let _ = self.eval_expr(&ie.condition, &mut false_state);
        if let Some(token) = token {
            remove_token(&mut false_state, token);
        }
        let branch_state = false_state.clone();
        if let Some(cont) = self.check_stmts(&ie.then_body, branch_state) {
            continuations.push(cont);
        }

        for (cond, body) in &ie.else_ifs {
            let token = self.gate_token_for_if_condition(cond, &false_state);
            let _ = self.eval_expr(cond, &mut false_state);
            if let Some(token) = token {
                remove_token(&mut false_state, token);
            }
            let branch_state = false_state.clone();
            if let Some(cont) = self.check_stmts(body, branch_state) {
                continuations.push(cont);
            }
        }

        if let Some(else_body) = &ie.else_body {
            if let Some(cont) = self.check_stmts(else_body, false_state) {
                continuations.push(cont);
            }
        } else {
            continuations.push(false_state);
        }

        if continuations.is_empty() {
            None
        } else {
            Some(join_states(continuations))
        }
    }

    fn check_match(&mut self, m: &MatchBlock, mut state: State) -> Option<State> {
        let gate_token = self.match_gate_token(&m.subject, &state);
        let subject_value = self.eval_expr(&m.subject, &mut state);
        if let Some(token) = gate_token {
            remove_token(&mut state, token);
        }
        let mut pattern_value = subject_value;
        if let Some(token) = gate_token {
            pattern_value.pending.remove(&token);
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
            let mut branch_state = state.clone();
            self.bind_pattern(&arm.node.pattern, &pattern_value, &mut branch_state);
            if let Some(cont) = self.check_stmt(&arm.node.body, branch_state) {
                continuations.push(cont);
            }
        }
        if !covered {
            continuations.push(state);
        }
        if continuations.is_empty() {
            None
        } else {
            Some(join_states(continuations))
        }
    }

    fn check_for(&mut self, loop_span: Site, f: &ForLoop, mut state: State) -> Option<State> {
        let cache_enabled = self.suppress_diagnostics;
        let cache_key = if cache_enabled {
            self.loop_cache_key(loop_span, &state)
        } else {
            None
        };
        if cache_enabled {
            if let Some(key) = &cache_key {
                if let Some((_, cached)) = self
                    .loop_cache
                    .get(&loop_span)
                    .and_then(|entries| entries.iter().find(|(entry, _)| entry == key))
                {
                    return Some(apply_cached_loop_state(&state, cached, key));
                }
            }
        }

        let iterable_value = self.eval_expr(&f.iterable, &mut state);
        let pre_loop = state;
        let loop_value = iterable_value.ordinary_assignment();
        let body_span = body_source_span(&f.body);

        let old_suppress = self.suppress_diagnostics;
        self.suppress_diagnostics = true;
        let mut head = pre_loop.clone();
        loop {
            let mut iteration_state = head.clone();
            self.assign_ordinary_binding(&mut iteration_state, &f.binding.node, &loop_value);
            let body_out = self.check_stmts(&f.body, iteration_state);
            let back_edge = body_out.map(|s| promote_loop_back_edge(&s, body_span));
            let next_head = match &back_edge {
                Some(back_edge) => join_two_states(&pre_loop, back_edge),
                None => pre_loop.clone(),
            };
            if next_head == head {
                break;
            }
            head = next_head;
        }
        self.suppress_diagnostics = old_suppress;

        let mut iteration_state = head.clone();
        self.assign_ordinary_binding(&mut iteration_state, &f.binding.node, &loop_value);
        let body_out = self.check_stmts(&f.body, iteration_state);
        let back_edge = body_out.map(|s| promote_loop_back_edge(&s, body_span));
        let after_loop = match back_edge {
            Some(back_edge) => join_states(vec![pre_loop, back_edge]),
            None => pre_loop,
        };
        if cache_enabled {
            if let Some(key) = cache_key {
                self.loop_cache
                    .entry(loop_span)
                    .or_default()
                    .push((key, after_loop.clone()));
            }
        }
        Some(after_loop)
    }

    fn check_spawn(&mut self, spawn: &SpawnStmt, mut state: State) -> Option<State> {
        if let Some(alias) = &spawn.alias {
            let value = self.eval_expr(alias, &mut state);
            self.emit_sink_value(&value, alias.span);
        }
        for option in &spawn.options {
            match &option.node {
                SpawnOption::KnowledgeFilter(expr)
                | SpawnOption::ConfidenceCap(expr)
                | SpawnOption::MemoryInit(_, expr) => {
                    let value = self.eval_expr(expr, &mut state);
                    self.emit_sink_value(&value, expr.span);
                }
                SpawnOption::Isolate(config) => {
                    let value = self.eval_expr(config.branch.as_ref(), &mut state);
                    self.emit_sink_value(&value, config.branch.span);
                }
            }
        }
        if let Some(binding) = &spawn.binding {
            self.assign_binding(
                &mut state,
                &binding.node,
                &AbstractValue::default(),
                None,
                false,
            );
        }
        Some(state)
    }

    // ── Binding and pattern helpers ────────────────────

    fn assign_binding(
        &mut self,
        state: &mut State,
        name: &str,
        value: &AbstractValue,
        direct: Option<Token>,
        is_direct: bool,
    ) {
        let assigned = AbstractValue {
            pending: value.pending.clone(),
            direct,
        };
        let mut tokens: Vec<Token> = assigned.pending.iter().copied().collect();
        if let Some(token) = assigned.direct {
            if !assigned.pending.contains(&token) {
                tokens.push(token);
            }
        }
        for token in tokens {
            if let Some(info) = self.origins.get_mut(&token.site) {
                if info.bound_name.is_none() {
                    info.bound_name = Some(name.to_string());
                }
                if is_direct && token.is_current() && info.direct_name.is_none() {
                    info.direct_name = Some(name.to_string());
                }
            }
        }
        state.bindings.insert(name.to_string(), assigned);
        if let Some(snapshots) = self.try_snapshots.last_mut() {
            snapshots.push(state.clone());
        }
    }

    fn assign_ordinary_binding(&mut self, state: &mut State, name: &str, value: &AbstractValue) {
        self.assign_binding(state, name, value, None, false);
    }

    fn bind_pattern(
        &mut self,
        pattern: &Spanned<Pattern>,
        value: &AbstractValue,
        state: &mut State,
    ) {
        match &pattern.node {
            Pattern::Wildcard => {}
            Pattern::Binding(name) => {
                self.assign_ordinary_binding(state, name, value);
            }
            Pattern::Constructor(_, subpatterns) => {
                for subpattern in subpatterns {
                    self.bind_pattern(subpattern, value, state);
                }
            }
        }
    }

    // ── Expression evaluator ──────────────────────────

    fn eval_expr(&mut self, expr: &Spanned<Expr>, state: &mut State) -> AbstractValue {
        match &expr.node {
            Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::TypeAccess(_, _) => {
                AbstractValue::default()
            }
            Expr::Ident(name) => state.bindings.get(name).cloned().unwrap_or_default(),
            Expr::Template(parts) => {
                let mut pending = HashSet::new();
                for part in parts {
                    match &part.node {
                        TemplatePart::Text(_) => {}
                        TemplatePart::Interp(child) | TemplatePart::RawInterp(child) => {
                            let value = self.eval_expr(child, state);
                            pending.extend(value.pending);
                        }
                    }
                }
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::Call(call) => {
                for arg in &call.args {
                    let value = self.eval_expr(&arg.node.value, state);
                    self.emit_sink_value(&value, expr.span);
                }
                AbstractValue::default()
            }
            Expr::Constructor(constructor) => {
                let mut pending = HashSet::new();
                for arg in &constructor.args {
                    let value = self.eval_expr(&arg.node.value, state);
                    pending.extend(value.pending);
                }
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::Reason(reason) => {
                let prompt = self.eval_expr(reason.prompt.as_ref(), state);
                self.emit_sink_value(&prompt, expr.span);
                AbstractValue::default()
            }
            Expr::Classify(classify) => {
                let input = self.eval_expr(classify.input.as_ref(), state);
                self.emit_sink_value(&input, expr.span);
                AbstractValue::default()
            }
            Expr::Search(query) => {
                let _ = self.eval_expr(query.as_ref(), state);
                AbstractValue::default()
            }
            Expr::Recall(query) => {
                let _ = self.eval_expr(query.as_ref(), state);
                AbstractValue::default()
            }
            Expr::Exec(cmd) => {
                let _ = self.eval_expr(cmd.as_ref(), state);
                let token = self.ensure_origin(expr, OriginKind::Exec);
                AbstractValue::from_token(token)
            }
            Expr::Command(command) => {
                let background = command.background.as_ref().is_some_and(|b| b.node);
                let _ = self.eval_expr(command.cmd.as_ref(), state);
                if let Some(working_dir) = &command.working_dir {
                    let _ = self.eval_expr(working_dir.as_ref(), state);
                }
                if let Some(env) = &command.env {
                    for entry in env {
                        let _ = self.eval_expr(&entry.node.value, state);
                    }
                }
                if background {
                    AbstractValue::default()
                } else {
                    let token = self.ensure_origin(expr, OriginKind::CommandRecord);
                    AbstractValue::from_token(token)
                }
            }
            Expr::CommandMethod(_name, args) | Expr::SessionMethod(_name, args) => {
                self.eval_args(args, state, Some(expr.span));
                AbstractValue::default()
            }
            Expr::Session(session) => {
                let _ = self.eval_expr(session.name.as_ref(), state);
                if let Some(agent) = &session.agent {
                    let _ = self.eval_expr(agent.as_ref(), state);
                }
                if let Some(prompt) = &session.prompt {
                    let _ = self.eval_expr(prompt.as_ref(), state);
                }
                if let Some(tools) = &session.tools {
                    let _ = self.eval_expr(tools.as_ref(), state);
                }
                if let Some(budget) = &session.budget {
                    let _ = self.eval_expr(budget.as_ref(), state);
                }
                if let Some(hook) = &session.on_progress {
                    self.eval_args(&hook.node.args, state, None);
                }
                if let Some(hook) = &session.on_complete {
                    self.eval_args(&hook.node.args, state, None);
                }
                if let Some(isolate) = &session.isolate {
                    let _ = self.eval_expr(isolate.branch.as_ref(), state);
                }
                AbstractValue::default()
            }
            Expr::Find(find) => {
                match &find.as_ref().kind {
                    FindKind::ByAlias(expr) => {
                        let _ = self.eval_expr(expr, state);
                    }
                    FindKind::AllByTemplate(_) | FindKind::AllByTemplateFiltered(_, _) => {}
                }
                AbstractValue::default()
            }
            Expr::TryOr(left, right) => {
                let before = state.clone();
                self.try_snapshots.push(Vec::new());
                let left_value = self.eval_expr(left.as_ref(), state);
                let snapshots = self.try_snapshots.pop().unwrap_or_default();
                let after_left = state.clone();
                let mut fallback_inputs = Vec::with_capacity(snapshots.len() + 2);
                fallback_inputs.push(before);
                fallback_inputs.extend(snapshots);
                fallback_inputs.push(after_left.clone());
                let mut right_state = join_states(fallback_inputs);
                let right_value = self.eval_expr(right.as_ref(), &mut right_state);
                let mut pending = left_value.pending;
                pending.extend(right_value.pending);
                *state = join_two_states(&after_left, &right_state);
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::Compose(items) => {
                if items.is_empty() {
                    return AbstractValue::default();
                }
                let mut last = self.eval_expr(&items[0], state);
                for item in &items[1..] {
                    let pipe_value = last.ordinary_assignment();
                    self.assign_ordinary_binding(state, "_pipe", &pipe_value);
                    last = self.eval_expr(item, state);
                }
                last
            }
            Expr::FanOut(items) => {
                let mut pending = HashSet::new();
                for item in items {
                    let value = self.eval_expr(item, state);
                    pending.extend(value.pending);
                }
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) => {
                let value = self.eval_expr(inner.as_ref(), state);
                AbstractValue {
                    pending: value.pending,
                    direct: None,
                }
            }
            Expr::Paren(inner) => self.eval_expr(inner.as_ref(), state),
            Expr::ArrayLit(items) => {
                let mut pending = HashSet::new();
                for item in items {
                    let value = self.eval_expr(item, state);
                    pending.extend(value.pending);
                }
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::Index(container, index) => {
                let container_value = self.eval_expr(container.as_ref(), state);
                let index_value = self.eval_expr(index.as_ref(), state);
                let mut pending = container_value.pending;
                pending.extend(index_value.pending);
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            // Knowledge calls share `recall`'s and `learn`'s information-flow
            // rule: their arguments are not sinks, so a command result
            // interpolated into the query, id, bound or supersede text is
            // allowed.
            Expr::MethodCall(recv, _, args) if expr.node.knowledge_call().is_some() => {
                let _ = self.eval_expr(recv.as_ref(), state);
                for arg in args {
                    let _ = self.eval_expr(&arg.node.value, state);
                }
                AbstractValue::default()
            }
            Expr::MethodCall(recv, _method, args) => {
                let receiver = self.eval_expr(recv.as_ref(), state);
                self.eval_args(args, state, Some(expr.span));
                AbstractValue {
                    pending: receiver.pending,
                    direct: None,
                }
            }
            Expr::BinOp(..) => {
                let mut pending = HashSet::new();
                crate::ast::walk_binop_operands(expr, &mut |child| {
                    let value = self.eval_expr(child, state);
                    pending.extend(value.pending);
                });
                AbstractValue {
                    pending,
                    direct: None,
                }
            }
            Expr::UnaryOp(_op, inner) => {
                let value = self.eval_expr(inner.as_ref(), state);
                AbstractValue {
                    pending: value.pending,
                    direct: None,
                }
            }
        }
    }

    fn eval_args(&mut self, args: &[Spanned<CallArg>], state: &mut State, sink_span: Option<Span>) {
        for arg in args {
            let value = self.eval_expr(&arg.node.value, state);
            if let Some(span) = sink_span {
                self.emit_sink_value(&value, span);
            } else {
                self.emit_sink_value(&value, arg.node.value.span);
            }
        }
    }

    // ── Gate recognition ───────────────────────────────

    fn command_token_from_name(&self, name: &str, state: &State) -> Option<Token> {
        let value = state.bindings.get(name)?;
        let token = value.direct?;
        if !token.is_current() {
            return None;
        }
        let info = self.origins.get(&token.site)?;
        (info.kind == OriginKind::CommandRecord).then_some(token)
    }

    fn confidence_gate_token(&self, name: &str, state: &State) -> Option<Token> {
        let value = state.bindings.get(name)?;
        let token = value.direct?;
        if !token.is_current() {
            return None;
        }
        let info = self.origins.get(&token.site)?;
        matches!(info.kind, OriginKind::CommandRecord | OriginKind::Exec).then_some(token)
    }

    fn gate_field_atom(&self, expr: &Spanned<Expr>, state: &State) -> Option<(GateField, Token)> {
        let expr = strip_parens(expr);
        match &expr.node {
            Expr::FieldAccess(base, field) => {
                let field = match field.node.as_str() {
                    "success" => GateField::Success,
                    "exit_code" => GateField::ExitCode,
                    _ => return None,
                };
                let base = strip_parens(base);
                let Expr::Ident(name) = &base.node else {
                    return None;
                };
                let token = self.command_token_from_name(name, state)?;
                Some((field, token))
            }
            Expr::Compose(items) if items.len() == 2 => {
                let left = strip_parens(&items[0]);
                let Expr::Ident(name) = &left.node else {
                    return None;
                };
                let token = self.command_token_from_name(name, state)?;
                let right = strip_parens(&items[1]);
                let Expr::FieldAccess(pipe, field) = &right.node else {
                    return None;
                };
                let pipe = strip_parens(pipe);
                let Expr::Ident(pipe_name) = &pipe.node else {
                    return None;
                };
                if pipe_name != "_pipe" {
                    return None;
                }
                let field = match field.node.as_str() {
                    "success" => GateField::Success,
                    "exit_code" => GateField::ExitCode,
                    _ => return None,
                };
                Some((field, token))
            }
            _ => None,
        }
    }

    fn comparison_gate_token(
        &self,
        field_expr: &Spanned<Expr>,
        op: BinOp,
        literal_expr: &Spanned<Expr>,
        state: &State,
    ) -> Option<Token> {
        let (field, token) = self.gate_field_atom(field_expr, state)?;
        comparison_literal_allowed(field, op, literal_expr).then_some(token)
    }

    fn pipe_field_access_kind(&self, expr: &Spanned<Expr>) -> Option<GateField> {
        let expr = strip_parens(expr);
        let Expr::FieldAccess(pipe, field) = &expr.node else {
            return None;
        };
        let pipe = strip_parens(pipe);
        let Expr::Ident(pipe_name) = &pipe.node else {
            return None;
        };
        if pipe_name != "_pipe" {
            return None;
        }
        match field.node.as_str() {
            "success" => Some(GateField::Success),
            "exit_code" => Some(GateField::ExitCode),
            _ => None,
        }
    }

    fn pipe_rhs_condition_is_gate(&self, expr: &Spanned<Expr>) -> bool {
        let expr = strip_parens(expr);
        match &expr.node {
            Expr::UnaryOp(op, inner) if op.node == UnaryOp::Not => {
                self.pipe_rhs_condition_is_gate(inner.as_ref())
            }
            Expr::BinOp(left, op, right) if matches!(op.node, BinOp::Eq | BinOp::Ne) => {
                if let Some(field) = self.pipe_field_access_kind(left) {
                    comparison_literal_allowed(field, op.node, right)
                } else if let Some(field) = self.pipe_field_access_kind(right) {
                    comparison_literal_allowed(field, op.node, left)
                } else {
                    false
                }
            }
            _ => self.pipe_field_access_kind(expr) == Some(GateField::Success),
        }
    }

    fn pipe_condition_gate_token(&self, expr: &Spanned<Expr>, state: &State) -> Option<Token> {
        let Expr::Compose(items) = &expr.node else {
            return None;
        };
        if items.len() != 2 {
            return None;
        }
        let left = strip_parens(&items[0]);
        let Expr::Ident(name) = &left.node else {
            return None;
        };
        let token = self.command_token_from_name(name, state)?;
        let right = strip_parens(&items[1]);
        self.pipe_rhs_condition_is_gate(right).then_some(token)
    }

    fn gate_token_for_if_condition(&self, expr: &Spanned<Expr>, state: &State) -> Option<Token> {
        let expr = strip_parens(expr);
        if let Some(token) = self.pipe_condition_gate_token(expr, state) {
            return Some(token);
        }
        match &expr.node {
            Expr::UnaryOp(op, inner) if op.node == UnaryOp::Not => {
                self.gate_token_for_if_condition(inner.as_ref(), state)
            }
            Expr::BinOp(left, op, right) if matches!(op.node, BinOp::Eq | BinOp::Ne) => self
                .comparison_gate_token(left.as_ref(), op.node, right.as_ref(), state)
                .or_else(|| {
                    self.comparison_gate_token(right.as_ref(), op.node, left.as_ref(), state)
                }),
            _ => match self.gate_field_atom(expr, state) {
                Some((GateField::Success, token)) => Some(token),
                _ => None,
            },
        }
    }

    fn match_gate_token(&self, subject: &Spanned<Expr>, state: &State) -> Option<Token> {
        self.gate_field_atom(subject, state).map(|(_, token)| token)
    }

    // ── Diagnostic emission ───────────────────────────────

    fn ensure_origin(&mut self, expr: &Spanned<Expr>, kind: OriginKind) -> Token {
        let site: Site = (expr.span.start, expr.span.end);
        let (line, column) = self.line_col_at(expr.span.start);
        self.origins.entry(site).or_insert_with(|| OriginInfo {
            kind,
            line,
            column,
            bound_name: None,
            direct_name: None,
        });
        Token::current(site)
    }

    fn line_col_at(&self, offset: usize) -> (usize, usize) {
        match self.source {
            Some(source) => {
                let end = offset.min(source.len());
                let prefix = source.get(..end).unwrap_or("");
                let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
                let column = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
                (line, column)
            }
            None => (1, 1),
        }
    }

    fn loop_cache_key(&self, loop_span: Site, state: &State) -> Option<LoopCacheKey> {
        // Key on the entry values for names mentioned in the loop (plus the
        // implicit `_pipe`); unrelated outer bindings are preserved on reuse.
        let text = self.source?.get(loop_span.0..loop_span.1)?;
        let mut candidates = identifiers_in(text);
        candidates.insert("_pipe".to_string());
        let mut key: Vec<(String, Option<AbstractValue>)> = candidates
            .into_iter()
            .map(|name| {
                let value = state.bindings.get(&name).cloned();
                (name, value)
            })
            .collect();
        key.sort_by(|a, b| a.0.cmp(&b.0));
        Some(key)
    }

    fn emit_stage_exports(
        &mut self,
        state: &State,
        stage_span: Span,
        export_names: &HashSet<String>,
    ) {
        let mut names: Vec<&String> = export_names.iter().collect();
        names.sort();
        for name in names {
            if let Some(value) = state.bindings.get(name) {
                self.emit_sink_value(value, stage_span);
            }
        }
    }

    fn emit_sink_value(&mut self, value: &AbstractValue, span: Span) {
        if self.suppress_diagnostics {
            return;
        }
        let mut tokens: Vec<Token> = value.pending.iter().copied().collect();
        tokens.sort_unstable();
        for token in tokens {
            self.emit_token_error(token, span);
        }
    }

    fn emit_token_error(&mut self, token: Token, span: Span) {
        if self.suppress_diagnostics {
            return;
        }
        if !self.reported.insert((span.start, span.end, token)) {
            return;
        }
        let info = self.origins.get(&token.site);
        let kind = info.map(|i| i.kind).unwrap_or(OriginKind::CommandRecord);
        let (line, column) = info.map(|i| (i.line, i.column)).unwrap_or((1, 1));
        let bound_name = info.and_then(|i| i.bound_name.clone());
        let direct_name = info.and_then(|i| i.direct_name.clone());
        let historical = token.kind == TokenKind::Historical;

        let subject = match &bound_name {
            Some(name) => format!("command result '{name}' (line {line}, column {column})"),
            None => format!("command result (line {line}, column {column})"),
        };
        let subject = if historical {
            format!("{subject} from an earlier loop iteration")
        } else {
            subject
        };
        let current_direct = if historical {
            None
        } else {
            direct_name.clone()
        };
        let checking = match (kind, &current_direct) {
            (OriginKind::CommandRecord, Some(name)) => format!("checking '{name}.success'"),
            (OriginKind::CommandRecord, None) => "checking its success field".to_string(),
            (OriginKind::Exec, Some(name)) => {
                format!("checking confidence with 'when {name}.sure'")
            }
            (OriginKind::Exec, None) => "checking confidence dispatch".to_string(),
        };
        let help = if historical {
            "check each result in the iteration that produces it".to_string()
        } else {
            match (kind, &direct_name) {
                (OriginKind::CommandRecord, Some(name)) => {
                    format!("check {name}.success right after the command runs")
                }
                (OriginKind::CommandRecord, None) => {
                    "check the command result's success field right after the command runs"
                        .to_string()
                }
                (OriginKind::Exec, Some(name)) => {
                    format!("dispatch with 'when {name}.sure -> ...' right after the exec runs")
                }
                (OriginKind::Exec, None) => {
                    "dispatch with 'when <binding>.sure -> ...' right after the exec runs"
                        .to_string()
                }
            }
        };

        self.diagnostics.push(
            Diagnostic::error(
                "E150",
                self.file,
                format!("{subject} used before {checking}"),
                span.start..span.end,
                "this decision may overrule a failed command",
            )
            .with_help(help),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateField {
    Success,
    ExitCode,
}

fn strip_parens(mut expr: &Spanned<Expr>) -> &Spanned<Expr> {
    loop {
        match &expr.node {
            Expr::Paren(inner) => expr = inner,
            _ => return expr,
        }
    }
}

fn comparison_literal_allowed(field: GateField, op: BinOp, literal_expr: &Spanned<Expr>) -> bool {
    let literal = strip_parens(literal_expr);
    matches!(
        (&literal.node, field, op),
        (Expr::BoolLit(_), GateField::Success, BinOp::Eq)
            | (
                Expr::NumberLit(_),
                GateField::ExitCode,
                BinOp::Eq | BinOp::Ne
            )
    )
}

fn is_direct_command_binding(expr: &Spanned<Expr>) -> bool {
    match &expr.node {
        Expr::Command(command) => !command.background.as_ref().is_some_and(|b| b.node),
        Expr::Exec(_) => true,
        Expr::Paren(inner) => is_direct_command_binding(inner),
        _ => false,
    }
}

fn body_source_span(body: &[Spanned<Stmt>]) -> Option<Site> {
    let first = body.first()?;
    let end = body.iter().map(|stmt| stmt.span.end).max()?;
    Some((first.span.start, end))
}

fn collect_stage_export_names(stmts: &[Spanned<Stmt>]) -> HashSet<String> {
    let mut names = HashSet::new();
    for stmt in stmts {
        collect_stmt_export_names(stmt, &mut names);
    }
    names
}

fn collect_stmt_export_names(stmt: &Spanned<Stmt>, names: &mut HashSet<String>) {
    match &stmt.node {
        Stmt::Bind(name, _) => {
            names.insert(name.node.clone());
        }
        Stmt::Spawn(spawn) => {
            if let Some(binding) = &spawn.binding {
                names.insert(binding.node.clone());
            }
        }
        Stmt::IfElse(ie) => {
            for child in &ie.then_body {
                collect_stmt_export_names(child, names);
            }
            for (_, body) in &ie.else_ifs {
                for child in body {
                    collect_stmt_export_names(child, names);
                }
            }
            if let Some(body) = &ie.else_body {
                for child in body {
                    collect_stmt_export_names(child, names);
                }
            }
        }
        Stmt::When(when) => {
            for clause in &when.clauses {
                collect_stmt_export_names(&clause.node.body, names);
            }
            if let Some(else_clause) = &when.else_body {
                collect_stmt_export_names(&else_clause.node.body, names);
            }
        }
        Stmt::For(_) | Stmt::Match(_) => {}
        _ => {}
    }
}

fn identifiers_in(text: &str) -> HashSet<String> {
    let bytes = text.as_bytes();
    let mut names = HashSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphabetic() || bytes[index] == b'_' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            names.insert(text[start..index].to_string());
        } else {
            index += 1;
        }
    }
    names
}

fn apply_cached_loop_state(state: &State, cached: &State, key: &LoopCacheKey) -> State {
    let mut result = state.clone();
    for (name, _) in key {
        match cached.bindings.get(name) {
            Some(value) => {
                result.bindings.insert(name.clone(), value.clone());
            }
            None => {
                result.bindings.remove(name);
            }
        }
    }
    result
}

// ── Abstract domain operations ────

fn join_two_states(a: &State, b: &State) -> State {
    let mut names: HashSet<&String> = HashSet::new();
    names.extend(a.bindings.keys());
    names.extend(b.bindings.keys());
    let mut bindings = HashMap::new();
    for name in names {
        let (pending, direct) = match (a.bindings.get(name), b.bindings.get(name)) {
            (Some(x), Some(y)) => {
                let mut pending = x.pending.clone();
                pending.extend(y.pending.iter().copied());
                let direct = match (x.direct, y.direct) {
                    (Some(dx), Some(dy)) if dx == dy => Some(dx),
                    _ => None,
                };
                (pending, direct)
            }
            (Some(x), None) | (None, Some(x)) => (x.pending.clone(), None),
            (None, None) => unreachable!("name came from one of the joined states"),
        };
        bindings.insert(name.clone(), AbstractValue { pending, direct });
    }
    State { bindings }
}

fn join_states(states: Vec<State>) -> State {
    // Single pass over every entry: folding `join_two_states` re-walked the
    // accumulated bindings for each arm, which is quadratic when arms bind
    // distinct names (a 10 000-arm match took ~100 s in a debug build).
    let count = states.len();
    let mut bindings: HashMap<String, AbstractValue> = HashMap::new();
    let mut present: HashMap<&str, usize> = HashMap::new();
    for state in &states {
        for (name, value) in &state.bindings {
            *present.entry(name.as_str()).or_insert(0) += 1;
            match bindings.get_mut(name) {
                Some(acc) => {
                    acc.pending.extend(value.pending.iter().copied());
                    acc.direct = match (acc.direct, value.direct) {
                        (Some(a), Some(b)) if a == b => Some(a),
                        _ => None,
                    };
                }
                None => {
                    bindings.insert(name.clone(), value.clone());
                }
            }
        }
    }
    // A name absent from any state has no certain `direct` value.
    for (name, value) in &mut bindings {
        if present[name.as_str()] != count {
            value.direct = None;
        }
    }
    State { bindings }
}

/// Remove a gated token from every pending set. `direct` is independent
/// and is deliberately left untouched.
fn remove_token(state: &mut State, token: Token) {
    if token.kind == TokenKind::Historical {
        return;
    }
    for value in state.bindings.values_mut() {
        value.pending.remove(&token);
    }
}

fn site_inside(site: Site, span: Site) -> bool {
    site.0 >= span.0 && site.1 <= span.1
}

/// On a loop back-edge, every token created at a site inside the loop
/// body becomes Historical in every pending set, and a matching `direct` is
/// cleared.
fn promote_loop_back_edge(state: &State, body_span: Option<Site>) -> State {
    let Some(span) = body_span else {
        return state.clone();
    };
    let mut out = state.clone();
    for value in out.bindings.values_mut() {
        let mut promoted = HashSet::with_capacity(value.pending.len());
        for token in &value.pending {
            if token.kind == TokenKind::Current && site_inside(token.site, span) {
                promoted.insert(Token::historical(token.site));
            } else {
                promoted.insert(*token);
            }
        }
        if let Some(direct) = value.direct {
            if direct.kind == TokenKind::Current && site_inside(direct.site, span) {
                value.direct = None;
            }
        }
        value.pending = promoted;
    }
    out
}

// ── Shared helpers for uncertain_checker ────────────────────────

/// True when the bound expression is a foreground `command` record (#484).
pub(super) fn is_command_record(expr: &Spanned<Expr>) -> bool {
    match &expr.node {
        Expr::Command(c) => !c.background.as_ref().is_some_and(|b| b.node),
        Expr::Paren(inner) => is_command_record(inner),
        _ => false,
    }
}

/// Names of command bindings whose `.success` / `.exit_code` is read (#484).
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

fn base_name(expr: &Spanned<Expr>) -> Option<&str> {
    match &expr.node {
        Expr::Ident(name) => Some(name),
        Expr::FieldAccess(inner, _) | Expr::GlobAccess(inner) => base_name(inner),
        Expr::Paren(inner) => base_name(inner),
        _ => None,
    }
}

pub(crate) fn walk_children(expr: &Spanned<Expr>, f: &mut impl FnMut(&Spanned<Expr>)) {
    match &expr.node {
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::Ident(_) | Expr::TypeAccess(_, _) => {}
        Expr::Template(parts) => {
            for part in parts {
                match &part.node {
                    TemplatePart::Text(_) => {}
                    TemplatePart::Interp(child) | TemplatePart::RawInterp(child) => f(child),
                }
            }
        }
        Expr::Call(c) => {
            for arg in &c.args {
                f(&arg.node.value);
            }
        }
        Expr::Constructor(c) => {
            for arg in &c.args {
                f(&arg.node.value);
            }
        }
        Expr::Reason(r) => f(&r.prompt),
        Expr::Classify(c) => f(&c.input),
        Expr::Search(e)
        | Expr::Recall(e)
        | Expr::Exec(e)
        | Expr::Paren(e)
        | Expr::GlobAccess(e) => {
            f(e);
        }
        Expr::Command(c) => {
            f(&c.cmd);
            if let Some(wd) = &c.working_dir {
                f(wd);
            }
            if let Some(env) = &c.env {
                for entry in env {
                    f(&entry.node.value);
                }
            }
        }
        Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
            for arg in args {
                f(&arg.node.value);
            }
        }
        Expr::Session(session) => {
            f(&session.name);
            if let Some(agent) = &session.agent {
                f(agent);
            }
            if let Some(prompt) = &session.prompt {
                f(prompt);
            }
            if let Some(tools) = &session.tools {
                f(tools);
            }
            if let Some(budget) = &session.budget {
                f(budget);
            }
            if let Some(hook) = &session.on_progress {
                for arg in &hook.node.args {
                    f(&arg.node.value);
                }
            }
            if let Some(hook) = &session.on_complete {
                for arg in &hook.node.args {
                    f(&arg.node.value);
                }
            }
            if let Some(isolate) = &session.isolate {
                f(&isolate.branch);
            }
        }
        Expr::Find(find) => {
            if let FindKind::ByAlias(expr) = &find.as_ref().kind {
                f(expr);
            }
        }
        Expr::TryOr(a, b) | Expr::Index(a, b) => {
            f(a);
            f(b);
        }
        Expr::BinOp(..) => crate::ast::walk_binop_operands(expr, f),
        Expr::Compose(items) | Expr::FanOut(items) | Expr::ArrayLit(items) => {
            for item in items {
                f(item);
            }
        }
        Expr::FieldAccess(inner, _) => f(inner),
        Expr::MethodCall(recv, _, args) => {
            f(recv);
            for arg in args {
                f(&arg.node.value);
            }
        }
        Expr::UnaryOp(_, inner) => f(inner),
    }
}

// ── Tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn gate_errors(src: &str) -> Vec<String> {
        gate_diagnostics(src)
            .into_iter()
            .map(|d| d.message)
            .collect()
    }

    fn gate_diagnostics(src: &str) -> Vec<Diagnostic> {
        let program = parse(src).expect("parse failed");
        let path = std::env::temp_dir().join(format!(
            "forge-gate-test-{}-{}.forge",
            std::process::id(),
            TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, src).expect("write temp forge source");
        let diagnostics = check(&program, path.to_str().expect("utf-8 temp path"));
        let _ = std::fs::remove_file(&path);
        diagnostics
            .into_iter()
            .filter(|d| d.code == "E150")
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
    fn gate_through_alias_of_whole_result_is_flagged() {
        assert_flagged(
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
        // The body terminates in every `when` arm, so no back-edge
        // exists and the second iteration is unreachable.
        assert_clean(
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

    #[test]
    fn diagnostic_names_origin_and_line() {
        let src = "task t\n  gives Text\n  do\n    x = command \"false\"\n    give x.stdout\n";
        let msgs = gate_errors(src);
        assert_eq!(msgs.len(), 1, "expected one E150, got: {msgs:?}");
        assert_eq!(
            msgs[0],
            "command result 'x' (line 4, column 9) used before checking 'x.success'"
        );
    }

    #[test]
    fn unnamed_origin_diagnostic_omits_variable_name() {
        let src = "task t\n  gives Text\n  do\n    give (command \"false\").stdout\n";
        let msgs = gate_errors(src);
        assert_eq!(msgs.len(), 1, "expected one E150, got: {msgs:?}");
        assert!(
            msgs[0].starts_with("command result (line 4, column 11) used before checking"),
            "unexpected message: {}",
            msgs[0]
        );
        assert!(
            !msgs[0].contains("'command'"),
            "unnamed origin must not invent a variable name: {}",
            msgs[0]
        );
    }

    #[test]
    fn exec_origin_diagnostic_names_confidence_dispatch() {
        let src = "task t\n  gives Text\n  do\n    x = exec \"false\"\n    give x\n";
        let diagnostics = gate_diagnostics(src);
        assert_eq!(
            diagnostics.len(),
            1,
            "expected one E150, got: {:?}",
            diagnostics
        );
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.message,
            "command result 'x' (line 4, column 9) used before checking confidence with 'when x.sure'"
        );
        assert!(
            !diagnostic.message.contains(".success"),
            "exec has no .success field: {}",
            diagnostic.message
        );
        let help = diagnostic.help.as_deref().unwrap_or("");
        assert!(
            help.contains("when x.sure") && !help.contains(".success"),
            "exec help must name confidence dispatch, got: {help}"
        );
    }

    #[test]
    fn exec_piped_into_oracle_prompt_is_flagged() {
        assert_flagged(
            r#"
task summarize_dir
  gives Text
  do
    summary = exec "ls -la" >> reason "List the file count from: {_pipe}"
    when summary.sure -> give summary
    else -> give "could not summarize"
"#,
        );
    }

    #[test]
    fn loop_chain_needing_three_iterations_is_flagged() {
        // Every `when` arm returns, so the loop body has no back-edge.
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    a = "clean"
    b = "clean"
    for i in [1, 2, 3]
      v = reason "judge {a}"
      a = b
      b = x.stdout
      when v.sure -> give v
      else -> give "unknown"
"#,
        );
    }

    #[test]
    fn shadowing_loop_variable_over_empty_list_keeps_outer_unchecked() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    out = x.stdout
    for out in []
      say out
    give out
"#,
        );
    }

    #[test]
    fn pipe_underscore_pipe_gates_stage_value_not_outer_alias() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    y = command "true"
    _pipe = x
    if y >> _pipe.success
      say "ok"
    give x.stdout
"#,
        );
    }

    #[test]
    fn pipe_underscore_pipe_gates_stage_value() {
        assert_clean(
            r#"
task t
  gives Text
  do
    y = command "true"
    if y >> _pipe.success
      say "ok"
    give y.stdout
"#,
        );
    }

    #[test]
    fn match_binding_arm_inherits_subject_origins() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    match x.stdout
      out -> give out
"#,
        );
    }

    #[test]
    fn match_constructor_subpattern_inherits_subject_origins() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    match x.stdout
      Report(out) -> give out
      _ -> give "ok"
"#,
        );
    }

    #[test]
    fn inline_parenthesised_command_field_then_give_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    out = (command "false").stdout
    give out
"#,
        );
    }

    #[test]
    fn try_or_exec_result_then_give_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    out = try exec "false" or "fallback"
    give out
"#,
        );
    }

    #[test]
    fn spawn_options_evaluated_before_rebinding_same_name() {
        assert_flagged(
            r#"
agent child
  on start
    say "ok"

agent a
  on start
    x = command "cargo test"
    x = spawn child as "child"
      with memory topic: x.stdout
"#,
        );
    }

    #[test]
    fn memory_index_call_argument_is_flagged() {
        assert_flagged(
            r#"
agent a
  memory
    items: Text[]
  on start
    x = command "cargo test"
    memory.items[idx(x.stdout)] = "new"
"#,
        );
    }

    #[test]
    fn command_env_oracle_prompt_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    y = command "true" env { REPORT: reason "judge {x.stdout}" }
    give "done"
"#,
        );
    }

    #[test]
    fn session_prompt_call_and_complete_emit_are_flagged() {
        let msgs = gate_errors(
            r#"
agent a
  on start
    x = command "cargo test"
    result = session "helper" agent "mock" prompt "{relay(x.stdout)}" on complete -> emit Done(text: x.stdout)
"#,
        );
        assert_eq!(msgs.len(), 2, "expected call and emit E150s, got: {msgs:?}");
        assert!(
            msgs.iter().all(|m| m.contains("used before checking")),
            "unexpected messages: {msgs:?}"
        );
    }

    #[test]
    fn spawn_isolate_branch_call_argument_is_flagged() {
        assert_flagged(
            r#"
agent specialist
  on start
    say "ok"

agent a
  on start
    x = command "cargo test"
    child = spawn specialist as "spec"
      isolate worktree "{relay(x.stdout)}"
"#,
        );
    }

    #[test]
    fn discarded_pipe_stage_origins_do_not_flow() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    clean = x.stdout >> "clean"
    give clean
"#,
        );
    }

    #[test]
    fn endpoint_body_alias_then_give_is_flagged() {
        assert_flagged(
            r#"
endpoint handle() -> Text
  x = command "cargo test"
  out = x.stdout
  give out
"#,
        );
    }

    #[test]
    fn stuck_body_alias_then_give_is_flagged() {
        assert_flagged(
            r#"
agent a
  on start
    say "ok"
  if stuck for 3 turns
    x = command "cargo test"
    out = x.stdout
    give out
"#,
        );
    }

    #[test]
    fn rebound_origin_in_branch_not_cleared_by_later_gate_is_flagged() {
        let msgs = gate_errors(
            r#"
task t
  gives Text
  do
    x = command "cargo test"
    flag = true
    if flag
      x = command "cargo build"
    if x.success
      give x.stdout
"#,
        );
        assert_eq!(msgs.len(), 2, "expected two origin E150s, got: {msgs:?}");
        assert!(
            msgs.iter().all(|m| m.contains("(line ")),
            "expected origin lines in messages: {msgs:?}"
        );
    }

    #[test]
    fn gating_each_result_where_produced_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    flag = true
    if flag
      x = command "cargo test"
      if x.success
        give x.stdout
    else
      x = command "cargo build"
      if x.success
        give x.stdout
    give "done"
"#,
        );
    }

    #[test]
    fn alias_whole_result_gate_is_flagged() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    r = command "cargo test"
    r2 = r
    if r2.success
      say "ok"
    give r.stdout
"#,
        );
    }

    #[test]
    fn direct_gate_clears_field_alias() {
        assert_clean(
            r#"
task t
  gives Text
  do
    r = command "cargo test"
    r2 = r
    if r.success
      say "ok"
    give r2.stdout
"#,
        );
    }

    // ── Rule tests ─────────────────────

    #[test]
    fn r3_new_loop_variable_is_kept_but_unused_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    for v in [x.stdout]
      say v
    give "done"
"#,
        );
    }

    #[test]
    fn r3_loop_variable_survives_after_loop() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    for v in [x.stdout]
      say v
    give v
"#,
        );
    }

    #[test]
    fn r3_match_pattern_name_survives_after_arm() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    match x.stdout
      out -> say out
    give out
"#,
        );
    }

    #[test]
    fn r3_pipe_assignment_persists_after_compose() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    d = x.stdout >> "clean"
    give _pipe
"#,
        );
    }

    #[test]
    fn r3_pipe_overwrites_existing_pipe_binding() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    _pipe = "clean"
    d = x.stdout >> "clean"
    give _pipe
"#,
        );
    }

    #[test]
    fn r4_success_boolean_comparison_is_a_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.success == true
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_reversed_success_boolean_comparison_is_a_gate() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    if false == x.success
      give "no"
    else
      give x.stdout
"#,
        );
    }

    #[test]
    fn r4_not_success_and_parenthesised_are_gates() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    if not (x.success)
      give "failed"
    else
      give x.stdout
"#,
        );
    }

    #[test]
    fn r4_exit_code_number_comparison_and_reversed_not_equal_are_gates() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.exit_code == 0
      give x.stdout
    else
      if 0 != x.exit_code
        give "failed"
      else
        give "ok"
"#,
        );
    }

    #[test]
    fn r4_boolean_combination_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    flag = true
    if x.success and flag
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_or_combination_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.success or false
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_try_or_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    if try x.success or true
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_wrong_literal_type_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.success == 1
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_wrong_field_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.stdout
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_bare_exit_code_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    if x.exit_code
      give x.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_pipe_comparison_wrappers_are_gates() {
        assert_clean(
            r#"
task t
  gives Text
  do
    y = command "false"
    if 0 != (y >> _pipe.exit_code)
      give y.stdout
    else
      give "ok"
"#,
        );
    }

    #[test]
    fn r4_pipe_boolean_combination_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    y = command "false"
    flag = true
    if (y >> _pipe.success) and flag
      give y.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_pipe_no_paren_comparison_wrappers_are_gates() {
        assert_clean(
            r#"
task t
  gives Text
  do
    y = command "false"
    if y >> _pipe.success == true
      give y.stdout
    else
      give "ok"
"#,
        );
        assert_clean(
            r#"
task t
  gives Text
  do
    y = command "false"
    if y >> _pipe.exit_code != 0
      give y.stdout
    else
      give "ok"
"#,
        );
    }

    #[test]
    fn r4_pipe_compose_boolean_combination_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    y = command "false"
    flag = true
    if y >> _pipe.success and flag
      give y.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_pipe_requires_direct_name_subject() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    y = command "false"
    alias = y
    if alias >> _pipe.success
      give y.stdout
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r4_when_sure_threshold_still_dispatches() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = exec "false"
    when x.sure(above: 0.9) -> give x
    else -> give "no"
"#,
        );
    }

    #[test]
    fn r5_else_if_gate_does_not_reach_earlier_branch() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    flag = true
    if flag
      give x.stdout
    else if x.success
      give "ok"
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r5_second_else_if_gate_does_not_reach_first_branch() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    y = command "true"
    if x.success
      give y.stdout
    else if y.success
      give "ok"
    else
      give "no"
"#,
        );
    }

    #[test]
    fn r5_else_if_gate_applies_its_branch_and_after() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    flag = false
    if flag
      give "early"
    else if x.success
      give x.stdout
    else
      give x.stdout
"#,
        );
    }

    #[test]
    fn r5_when_clause_gate_does_not_reach_earlier_clause() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    y = command "true"
    when x.sure -> give y.stdout
    when y.sure -> give "ok"
    else -> give "no"
"#,
        );
    }

    #[test]
    fn r5_when_clause_gates_false_path_and_later_clauses() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    when x.sure -> give "ok"
    when x.unsure -> give x.stdout
    else -> give x.stdout
"#,
        );
    }

    #[test]
    fn r5_match_gate_applies_before_arms_and_no_match_path() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    match x.exit_code
      Zero -> say "zero"
    give x.stdout
"#,
        );
    }

    #[test]
    fn r5_match_constructor_arm_has_no_match_path() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    match x.stdout
      Report(out) -> say out
    give x.stdout
"#,
        );
    }

    #[test]
    fn r6_returning_if_paths_do_not_enter_later_join() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    flag = true
    if flag
      give "ok"
    else
      give "no"
    give x.stdout
"#,
        );
    }

    #[test]
    fn r6_if_without_else_keeps_fallthrough_path() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    flag = true
    if flag
      give "ok"
    give x.stdout
"#,
        );
    }

    #[test]
    fn r8_historical_origin_is_reported() {
        let src = r#"
task t
  gives Text
  do
    saved = "clean"
    for i in [1, 2]
      x = command "false"
      saved = x.stdout
    give saved
"#;
        let diagnostics = gate_diagnostics(src);
        assert_eq!(
            diagnostics.len(),
            1,
            "expected one E150, got: {diagnostics:?}"
        );
        assert!(
            diagnostics[0]
                .message
                .contains("from an earlier loop iteration"),
            "historical message missing phrase: {}",
            diagnostics[0].message
        );
        assert!(diagnostics[0].message.contains("used before checking"));
        let help = diagnostics[0].help.as_deref().unwrap_or("");
        assert!(
            help.contains("check each result in the iteration that produces it"),
            "historical help mismatch: {help}"
        );
    }

    #[test]
    fn r8_historical_direct_binding_is_not_a_gate() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    for i in [1, 2]
      x = command "false"
    if x.success
      say "ok"
    give x.stdout
"#,
        );
    }

    #[test]
    fn r8_loop_chain_with_nonterminating_body_eventually_flags() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    a = "clean"
    b = "clean"
    for i in [1, 2, 3]
      v = reason "judge {a}"
      a = b
      b = x.stdout
      say v
    give "done"
"#,
        );
    }

    #[test]
    fn r9_try_or_evaluates_fallback_from_joined_expression_state() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    out = try (x.stdout >> "clean") or _pipe
    give out
"#,
        );
    }

    #[test]
    fn r9_try_or_fallback_sees_intermediate_binding_states() {
        assert_flagged(
            r#"
#! boundary: server
use
  file.read

task t
  gives Text
  do
    _pipe = "clean"
    out = try ((command "false").stdout >> file.read("/no/such/file") >> "ignored") or _pipe
    give out
"#,
        );
    }

    #[test]
    fn r9_try_or_with_clean_branches_is_clean() {
        assert_clean(
            r#"
task t
  gives Text
  do
    out = try "a" or "b"
    give out
"#,
        );
    }

    #[test]
    fn r9_opaque_classify_result_is_empty_but_input_is_sunk() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    y = classify "{x.stdout}" into ["a", "b"]
    give y
"#,
        );
    }

    #[test]
    fn r9_opaque_call_result_is_empty_but_argument_is_sunk() {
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
    x = command "false"
    y = relay(x.stdout)
    give y
"#,
        );
    }

    #[test]
    fn r9_session_prompt_text_is_not_sunk() {
        assert_clean(
            r#"
agent a
  on start
    x = command "false"
    result = session "helper" agent "mock" prompt "{x.stdout}"
    give "done"
"#,
        );
    }

    #[test]
    fn r10_is_task_body_is_a_sink() {
        assert_flagged(
            r#"
task t
  is command "false"
"#,
        );
    }

    #[test]
    fn r10_reason_nested_in_say_prompt_is_sunk() {
        assert_flagged(
            r#"
task t
  gives Text
  do
    x = command "false"
    say reason "judge {x.stdout}"
    give "done"
"#,
        );
    }

    #[test]
    fn r10_flow_stage_exports_pending_bindings() {
        assert_flagged(
            r#"
flow f
  gives Text
  stage s
    x = command "false"
    out = x.stdout
    give "ok"
"#,
        );
    }

    #[test]
    fn r10_flow_stage_does_not_export_pipe_bindings() {
        assert_clean(
            r#"
flow f
  gives Text
  stage s
    clean = (command "false").stdout >> "clean"
    give clean
"#,
        );
    }

    #[test]
    fn r10_flow_stage_does_not_export_loop_only_bindings() {
        assert_clean(
            r#"
flow f
  gives Text
  stage s
    for i in [1]
      x = command "false"
      say x.stdout
    give "done"
"#,
        );
    }

    #[test]
    fn r10_flow_stage_exports_top_level_binding_sink() {
        assert_flagged(
            r#"
flow f
  gives Text
  stage s
    raw = (command "false").stdout
    give "done"
"#,
        );
    }

    #[test]
    fn r10_flow_stage_export_sees_loop_overwrite_of_top_level_name() {
        assert_flagged(
            r#"
flow f
  gives Text
  stage s
    out = "clean"
    for i in [1]
      x = command "false"
      out = x.stdout
    give "done"
"#,
        );
    }

    #[test]
    fn r10_spawn_alias_and_option_values_are_sinks() {
        let msgs = gate_errors(
            r#"
agent specialist
  on start
    say "ok"

agent a
  on start
    x = command "false"
    child = spawn specialist as "{x.stdout}"
      with confidence_cap: x.stdout
"#,
        );
        assert_eq!(
            msgs.len(),
            2,
            "expected alias and option E150s, got: {msgs:?}"
        );
    }

    #[test]
    fn r11_requires_condition_nested_sinks_are_checked_without_gate_credit() {
        assert_flagged(
            r#"
agent a
  on start
    requires reason "judge {(command "false").stdout}" == "ok" on fail: silent
    give "done"
"#,
        );
    }

    #[test]
    fn r11_requires_on_fail_give_is_a_sink() {
        assert_flagged(
            r#"
agent a
  on start
    requires true on fail: give (command "false").stdout
    give "done"
"#,
        );
    }

    #[test]
    fn r11_on_fail_give_does_not_flow_into_success_path() {
        assert_flagged(
            r#"
agent a
  on start(_pipe: Text)
    requires ((command "false").stdout >> true) on fail: give ("clean" >> "done")
    give _pipe
"#,
        );
    }

    #[test]
    fn r11_handler_parameters_start_empty() {
        assert_clean(
            r#"
agent a
  on start(x: Text)
    give x
"#,
        );
    }

    #[test]
    fn r12_non_direct_name_never_gets_success_suggestion() {
        let diagnostics = gate_diagnostics(
            r#"
task t
  gives Text
  do
    out = (command "false").stdout
    give out
"#,
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "expected one E150, got: {diagnostics:?}"
        );
        let diagnostic = &diagnostics[0];
        assert!(
            !diagnostic.message.contains("out.success"),
            "message suggested .success on non-direct alias: {}",
            diagnostic.message
        );
        let help = diagnostic.help.as_deref().unwrap_or("");
        assert!(
            !help.contains("out.success") && !help.contains(".success"),
            "help suggested .success on non-direct alias: {help}"
        );
    }

    #[test]
    fn r12_command_help_names_direct_binding() {
        let diagnostics = gate_diagnostics(
            r#"
task t
  gives Text
  do
    x = command "false"
    r = x
    give r.stdout
"#,
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "expected one E150, got: {diagnostics:?}"
        );
        let help = diagnostics[0].help.as_deref().unwrap_or("");
        assert!(
            help.contains("x.success") && help.contains("right after the command runs"),
            "unexpected command help: {help}"
        );
    }

    #[test]
    fn r8_n80_loop_chain_performance() {
        let n = 80;
        let mut src = String::from(
            "task t\n  gives Text\n  do\n    x = command \"false\"\n    a0 = \"clean\"\n",
        );
        for i in 1..=n {
            src.push_str(&format!("    a{i} = \"clean\"\n"));
        }
        src.push_str("    for i in [1]\n      a0 = x.stdout\n");
        for i in (1..=n).rev() {
            src.push_str(&format!("      a{i} = a{}\n", i - 1));
        }
        src.push_str(&format!("    give a{n}\n"));
        let started = std::time::Instant::now();
        assert_flagged(&src);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "n=80 loop checker took {:?}",
            started.elapsed()
        );
    }

    fn nested_loop_perf_source(n: usize) -> String {
        let mut src = String::from("task t\n  gives Text\n  do\n    x = command \"false\"\n");
        for i in 0..=n {
            src.push_str(&format!("    a{i} = \"clean\"\n"));
        }
        src.push_str("    b0 = x.stdout\n");
        for i in 1..=n {
            src.push_str(&format!("    b{i} = \"clean\"\n"));
        }
        src.push_str("    for i in [1]\n");
        for i in (1..=n).rev() {
            src.push_str(&format!("      a{i} = a{}\n", i - 1));
        }
        src.push_str("      a0 = x.stdout\n");
        src.push_str("      for j in [1]\n");
        for i in (1..=n).rev() {
            src.push_str(&format!("        b{i} = b{}\n", i - 1));
        }
        for i in 1..=n {
            src.push_str(&format!("      b{i} = \"clean\"\n"));
        }
        src.push_str("    give \"done\"\n");
        src
    }

    #[test]
    fn r8_nested_loop_fixed_point_performance() {
        let src = nested_loop_perf_source(80);
        let started = std::time::Instant::now();
        assert_clean(&src);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "nested n=80 loop checker took {:?}",
            started.elapsed()
        );
    }

    // ── Abstract domain unit tests ─────────────

    fn t_current(site: Site) -> Token {
        Token::current(site)
    }

    fn t_historical(site: Site) -> Token {
        Token::historical(site)
    }

    fn value(pending: &[Token], direct: Option<Token>) -> AbstractValue {
        AbstractValue::with_parts(pending.iter().copied().collect(), direct)
    }

    fn state(entries: &[(&str, AbstractValue)]) -> State {
        State::from_bindings(
            entries
                .iter()
                .map(|(name, val)| (name.to_string(), val.clone()))
                .collect(),
        )
    }

    #[test]
    fn domain_current_and_historical_tokens_are_distinct() {
        assert_ne!(t_current((1, 4)), t_historical((1, 4)));
    }

    #[test]
    fn domain_join_is_commutative() {
        let t1 = t_current((1, 4));
        let t2 = t_current((5, 8));
        let a = state(&[
            ("x", value(&[t1], Some(t1))),
            ("only_a", value(&[t1], None)),
        ]);
        let b = state(&[
            ("x", value(&[t1, t2], Some(t1))),
            ("only_b", value(&[t2], None)),
        ]);
        assert_eq!(
            join_states(vec![a.clone(), b.clone()]),
            join_states(vec![b, a])
        );
    }

    #[test]
    fn domain_join_is_associative() {
        let t1 = t_current((1, 4));
        let t2 = t_current((5, 8));
        let t3 = t_current((9, 12));
        let a = state(&[("x", value(&[t1], Some(t1))), ("a", value(&[t1], None))]);
        let b = state(&[("x", value(&[t1, t2], Some(t1))), ("b", value(&[t2], None))]);
        let c = state(&[("x", value(&[t3], Some(t3))), ("y", value(&[t3], None))]);
        let left = join_states(vec![a.clone(), join_states(vec![b.clone(), c.clone()])]);
        let right = join_states(vec![join_states(vec![a, b]), c]);
        assert_eq!(left, right);
    }

    #[test]
    fn domain_join_is_idempotent() {
        let t1 = t_current((1, 4));
        let t2 = t_current((5, 8));
        let a = state(&[("x", value(&[t1, t2], Some(t1))), ("y", value(&[t2], None))]);
        assert_eq!(join_states(vec![a.clone(), a.clone()]), a);
    }

    #[test]
    fn domain_join_direct_survives_only_when_every_path_has_the_same_direct() {
        let t1 = t_current((1, 4));
        let t2 = t_current((5, 8));
        let a = state(&[("x", value(&[t1, t2], Some(t1)))]);
        let b = state(&[("x", value(&[t1], Some(t1)))]);
        let joined = join_states(vec![a.clone(), b]);
        assert_eq!(joined.bindings["x"], value(&[t1, t2], Some(t1)));

        let different = state(&[("x", value(&[t2], Some(t2)))]);
        let joined = join_states(vec![a.clone(), different]);
        assert_eq!(joined.bindings["x"].direct, None);
        assert_eq!(joined.bindings["x"].pending, [t1, t2].into_iter().collect());
    }

    #[test]
    fn domain_join_literal_or_none_direct_clears_direct_but_unions_pending() {
        let t1 = t_current((1, 4));
        let with_direct = state(&[("x", value(&[t1], Some(t1)))]);
        let literal = state(&[("x", value(&[], None))]);
        let joined = join_states(vec![with_direct.clone(), literal]);
        assert_eq!(joined.bindings["x"].direct, None);
        assert_eq!(joined.bindings["x"].pending, [t1].into_iter().collect());
    }

    #[test]
    fn domain_join_missing_name_keeps_pending_and_clears_direct() {
        let t1 = t_current((1, 4));
        let present = state(&[("x", value(&[t1], Some(t1)))]);
        let missing = state(&[("y", value(&[], None))]);
        let joined = join_states(vec![present, missing]);
        assert_eq!(joined.bindings["x"].direct, None);
        assert_eq!(joined.bindings["x"].pending, [t1].into_iter().collect());
    }

    #[test]
    fn domain_promotion_turns_current_into_historical_everywhere() {
        let inside = t_current((10, 20));
        let outside = t_current((30, 40));
        let historical = t_historical((50, 60));
        let before = state(&[
            ("a", value(&[inside, outside, historical], Some(inside))),
            ("b", value(&[inside], None)),
        ]);
        let after = promote_loop_back_edge(&before, Some((5, 25)));
        assert_eq!(
            after.bindings["a"].pending,
            [t_historical((10, 20)), outside, historical]
                .into_iter()
                .collect()
        );
        assert_eq!(after.bindings["a"].direct, None);
        assert_eq!(
            after.bindings["b"].pending,
            [t_historical((10, 20))].into_iter().collect()
        );
    }

    #[test]
    fn domain_promotion_keeps_direct_outside_body_and_historical_untouched() {
        let inside_hist = t_historical((10, 20));
        let outside = t_current((30, 40));
        let before = state(&[
            ("a", value(&[outside], Some(outside))),
            ("b", value(&[inside_hist], None)),
        ]);
        let after = promote_loop_back_edge(&before, Some((5, 25)));
        assert_eq!(after.bindings["a"].direct, Some(outside));
        assert_eq!(
            after.bindings["b"].pending,
            [inside_hist].into_iter().collect()
        );
        assert_eq!(after.bindings["b"].direct, None);
    }

    #[test]
    fn domain_gate_removes_current_token_but_never_historical() {
        let current = t_current((1, 4));
        let historical = t_historical((1, 4));
        let unrelated = t_current((5, 8));
        let mut st = state(&[
            ("a", value(&[current, historical, unrelated], Some(current))),
            ("b", value(&[current], None)),
        ]);
        remove_token(&mut st, historical);
        assert!(st.bindings["a"].pending.contains(&historical));
        remove_token(&mut st, current);
        assert!(!st.bindings["a"].pending.contains(&current));
        assert!(!st.bindings["b"].pending.contains(&current));
        assert!(st.bindings["a"].pending.contains(&historical));
        assert!(st.bindings["a"].pending.contains(&unrelated));
        assert_eq!(st.bindings["a"].direct, Some(current));
    }

    #[test]
    fn recall_query_is_not_a_sink() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    r = recall "{x.stdout}"
    give r
"#,
        );
    }

    #[test]
    fn knowledge_query_args_are_not_sinks() {
        assert_clean(
            r#"
task t
  gives Text
  do
    x = command "false"
    r = knowledge.query(query: "{x.stdout}", max_tokens: 10)
    give r
"#,
        );
    }

    #[test]
    fn knowledge_list_and_open_args_are_not_sinks() {
        for src in [
            r#"
task t
  gives Text
  do
    x = command "false"
    r = knowledge.list(query: "{x.stdout}", limit: 5)
    give r
"#,
            r#"
task t
  gives Text
  do
    x = command "false"
    r = knowledge.open(id: "{x.stdout}", max_tokens: 10)
    give r
"#,
            r#"
task t
  gives Text
  do
    x = command "false"
    r = knowledge.supersede(id: "{x.stdout}", content: "{x.stderr}")
    give r
"#,
        ] {
            assert_clean(src);
        }
    }
}
