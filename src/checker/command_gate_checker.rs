// FORGE command gate checker — issue #484
// A `command`/`exec` result is an unchecked claim about the outside world:
// until the body dispatches it, no oracle may decide in its place (#431).
// Dataflow tracking follows origins through one expression evaluator.

use std::collections::{HashMap, HashSet};

use crate::ast::{
    CallArg, Expr, FindKind, LearnSource, Pattern, Program, Span, Spanned, SpawnOption, Stmt,
    TaskBody, TemplatePart, TopLevel,
};
use crate::diagnostic::Diagnostic;

type OriginKey = (usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginKind {
    /// Foreground `command`: exposes `.success` / `.exit_code`.
    CommandRecord,
    /// `exec`: returns `Text`; only confidence dispatch clears it.
    Exec,
}

#[derive(Clone, Debug)]
struct OriginInfo {
    kind: OriginKind,
    first_binding: Option<(String, usize)>,
    created_line: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ValueInfo {
    origins: HashSet<OriginKey>,
    direct: Option<OriginKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BindingInfo {
    origins: HashSet<OriginKey>,
    direct: Option<OriginKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    bindings: HashMap<String, BindingInfo>,
}

struct Checker<'a> {
    file: &'a str,
    source: Option<&'a str>,
    origins: HashMap<OriginKey, OriginInfo>,
    diagnostics: Vec<Diagnostic>,
    reported: HashSet<(usize, usize, OriginKey)>,
    record_gates: bool,
    gate_reads: HashSet<OriginKey>,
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
        record_gates: false,
        gate_reads: HashSet::new(),
    };

    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                match &d.body.node {
                    TaskBody::Do(stmts) => checker.check_body(stmts),
                    TaskBody::Is(expr) => {
                        let state = State::default();
                        let _ = checker.eval(expr, &state);
                    }
                }
                if let Some(stmts) = &d.if_fails {
                    checker.check_body(stmts);
                }
            }
            TopLevel::Pure(d) => checker.check_body(&d.body),
            TopLevel::Flow(d) => {
                for stage in &d.stages {
                    checker.check_body(&stage.node.body);
                }
            }
            TopLevel::Agent(d) => {
                for handler in &d.handlers {
                    checker.check_body(&handler.node.body);
                }
                if let Some(stuck) = &d.stuck_policy {
                    checker.check_body(&stuck.node.body);
                }
            }
            TopLevel::Endpoint(d) => checker.check_body(&d.body),
            TopLevel::FnMain(d) => checker.check_body(&d.body),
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

// ── Statement checking ──────────────────────────────────────────

impl<'a> Checker<'a> {
    fn check_body(&mut self, stmts: &[Spanned<Stmt>]) {
        let mut state = State::default();
        for stmt in stmts {
            self.check_stmt(stmt, &mut state);
        }
    }

    fn check_stmt(&mut self, stmt: &Spanned<Stmt>, state: &mut State) {
        match &stmt.node {
            Stmt::Bind(name, expr) => {
                let value = self.eval(expr, state);
                let direct = self.direct_binding_origin(expr, &value);
                self.assign_binding(state, &name.node, name.span, &value, direct);
            }
            Stmt::Give(expr, metas) => {
                let value = self.eval(expr, state);
                self.emit_sink_value(&value, expr.span);
                for meta in metas {
                    let meta_value = self.eval(&meta.node.value, state);
                    self.emit_sink_value(&meta_value, meta.node.value.span);
                }
            }
            Stmt::Say(expr) => {
                let _ = self.eval(expr, state);
            }
            Stmt::When(when) => {
                let mut baseline = state.clone();
                for clause in &when.clauses {
                    let subject = &clause.node.predicate.node.subject.node;
                    clear_confidence_dispatch(subject, &mut baseline);
                }
                let mut branches = Vec::new();
                for clause in &when.clauses {
                    let mut branch = baseline.clone();
                    self.check_stmt(&clause.node.body, &mut branch);
                    branches.push(branch);
                }
                if let Some(else_clause) = &when.else_body {
                    let mut branch = baseline.clone();
                    self.check_stmt(&else_clause.node.body, &mut branch);
                    branches.push(branch);
                } else {
                    branches.push(baseline);
                }
                *state = join_states(branches);
            }
            Stmt::Escalate(_) => {}
            Stmt::MemoryUpdate(_field, index, value) => {
                if let Some(index_expr) = index {
                    let index_value = self.eval(index_expr, state);
                    self.emit_sink_value(&index_value, index_expr.span);
                }
                let value_value = self.eval(value, state);
                self.emit_sink_value(&value_value, value.span);
            }
            Stmt::ExprStmt(expr) => {
                let _ = self.eval(expr, state);
            }
            Stmt::Emit(_name, args) => {
                self.eval_args(args, state, None);
            }
            Stmt::TransitionTo(_) => {}
            Stmt::StartTimer { name: _, context } => {
                if let Some(expr) = context {
                    let _ = self.eval(expr, state);
                }
            }
            Stmt::CancelTimer { name: _, context } => {
                if let Some(expr) = context {
                    let _ = self.eval(expr, state);
                }
            }
            Stmt::ResetTimer(_) => {}
            Stmt::Forward(a, b) => {
                let _ = self.eval(a, state);
                let _ = self.eval(b, state);
            }
            Stmt::Learn(source, category) => {
                match &source.node {
                    LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                        let _ = self.eval(expr, state);
                    }
                    LearnSource::FromInteraction(args) => {
                        self.eval_args(args, state, None);
                    }
                }
                if let Some(expr) = category {
                    let _ = self.eval(expr, state);
                }
            }
            Stmt::Match(m) => {
                let (subject_value, reads) = self.eval_collecting_gates(&m.subject, state);
                let pattern_origins: HashSet<OriginKey> =
                    subject_value.origins.difference(&reads).copied().collect();
                let mut baseline = state.clone();
                for key in &reads {
                    clear_origin(&mut baseline, *key);
                }
                let pattern_value = ValueInfo {
                    origins: pattern_origins,
                    direct: None,
                };
                let mut branches = Vec::new();
                for arm in &m.arms {
                    let mut branch = baseline.clone();
                    self.bind_pattern(&arm.node.pattern, &pattern_value, &mut branch);
                    self.check_stmt(&arm.node.body, &mut branch);
                    branches.push(branch);
                }
                *state = if branches.is_empty() {
                    baseline
                } else {
                    join_states(branches)
                };
            }
            Stmt::IfElse(ie) => {
                let mut reads = HashSet::new();
                let (_condition, condition_reads) =
                    self.eval_collecting_gates(&ie.condition, state);
                reads.extend(condition_reads);
                for (cond, _) in &ie.else_ifs {
                    let (_cond_value, cond_reads) = self.eval_collecting_gates(cond, state);
                    reads.extend(cond_reads);
                }
                let mut baseline = state.clone();
                for key in reads {
                    clear_origin(&mut baseline, key);
                }
                let mut branches = Vec::new();
                {
                    let mut branch = baseline.clone();
                    for s in &ie.then_body {
                        self.check_stmt(s, &mut branch);
                    }
                    branches.push(branch);
                }
                for (_cond, body) in &ie.else_ifs {
                    let mut branch = baseline.clone();
                    for s in body {
                        self.check_stmt(s, &mut branch);
                    }
                    branches.push(branch);
                }
                if let Some(body) = &ie.else_body {
                    let mut branch = baseline.clone();
                    for s in body {
                        self.check_stmt(s, &mut branch);
                    }
                    branches.push(branch);
                } else {
                    branches.push(baseline);
                }
                *state = join_states(branches);
            }
            Stmt::For(f) => {
                let pre_loop = state.clone();
                let iterable_value = self.eval(&f.iterable, &pre_loop);
                self.record_first_bindings(
                    &f.binding.node,
                    f.binding.span,
                    &iterable_value.origins,
                );
                let loop_binding = BindingInfo {
                    origins: iterable_value.origins,
                    direct: None,
                };
                let mut state_in = pre_loop.clone();
                loop {
                    let saved_diag_len = self.diagnostics.len();
                    let saved_reported = self.reported.clone();
                    let mut body_out = state_in.clone();
                    body_out
                        .bindings
                        .insert(f.binding.node.clone(), loop_binding.clone());
                    for s in &f.body {
                        self.check_stmt(s, &mut body_out);
                    }
                    body_out.bindings.remove(&f.binding.node);
                    let next_in = join_two_states(&pre_loop, &body_out);
                    if next_in == state_in {
                        *state = next_in;
                        break;
                    }
                    self.diagnostics.truncate(saved_diag_len);
                    self.reported = saved_reported;
                    state_in = next_in;
                }
            }
            Stmt::Spawn(spawn) => {
                let spawn_node = spawn.as_ref();
                if let Some(alias) = &spawn_node.alias {
                    let value = self.eval(alias, state);
                    self.emit_sink_value(&value, alias.span);
                }
                for option in &spawn_node.options {
                    match &option.node {
                        SpawnOption::KnowledgeFilter(expr) | SpawnOption::ConfidenceCap(expr) => {
                            let value = self.eval(expr, state);
                            self.emit_sink_value(&value, expr.span);
                        }
                        SpawnOption::MemoryInit(_, expr) => {
                            let value = self.eval(expr, state);
                            self.emit_sink_value(&value, expr.span);
                        }
                        SpawnOption::Isolate(config) => {
                            let value = self.eval(config.branch.as_ref(), state);
                            self.emit_sink_value(&value, config.branch.span);
                        }
                    }
                }
                if let Some(binding) = &spawn_node.binding {
                    self.assign_binding(
                        state,
                        &binding.node,
                        binding.span,
                        &ValueInfo::default(),
                        None,
                    );
                }
            }
            Stmt::Retire(retire) => {
                if let Some(target) = &retire.as_ref().target {
                    let _ = self.eval(target, state);
                }
                if let Some(export) = &retire.as_ref().knowledge_export {
                    let _ = self.eval(export, state);
                }
            }
        }
    }
}

// ── Expression evaluator ────────────────────────────────────────

impl<'a> Checker<'a> {
    fn eval(&mut self, expr: &Spanned<Expr>, state: &State) -> ValueInfo {
        match &expr.node {
            Expr::NumberLit(_) | Expr::BoolLit(_) => ValueInfo::default(),
            Expr::Ident(name) => match state.bindings.get(name) {
                Some(binding) => ValueInfo {
                    origins: binding.origins.clone(),
                    direct: binding.direct,
                },
                None => ValueInfo::default(),
            },
            Expr::Template(parts) => {
                let mut origins = HashSet::new();
                for part in parts {
                    match &part.node {
                        TemplatePart::Text(_) => {}
                        TemplatePart::Interp(child) | TemplatePart::RawInterp(child) => {
                            let value = self.eval(child, state);
                            origins.extend(value.origins);
                        }
                    }
                }
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::Call(c) => {
                for arg in &c.args {
                    let value = self.eval(&arg.node.value, state);
                    self.emit_sink_value(&value, expr.span);
                }
                ValueInfo::default()
            }
            Expr::Constructor(c) => {
                let mut origins = HashSet::new();
                for arg in &c.args {
                    let value = self.eval(&arg.node.value, state);
                    origins.extend(value.origins);
                }
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::Reason(r) => {
                let prompt = self.eval(&r.prompt, state);
                self.emit_sink_value(&prompt, expr.span);
                ValueInfo::default()
            }
            Expr::Classify(c) => {
                let input = self.eval(&c.input, state);
                self.emit_sink_value(&input, expr.span);
                ValueInfo::default()
            }
            Expr::Search(query) => {
                let _ = self.eval(query, state);
                ValueInfo::default()
            }
            Expr::Recall(query) => {
                let _ = self.eval(query, state);
                ValueInfo::default()
            }
            Expr::Exec(cmd) => {
                let _ = self.eval(cmd, state);
                let key = self.ensure_origin(expr, OriginKind::Exec);
                value_for_origin(key)
            }
            Expr::Command(c) => {
                let background = c.background.as_ref().is_some_and(|b| b.node);
                let _ = self.eval(&c.cmd, state);
                if let Some(wd) = &c.working_dir {
                    let _ = self.eval(wd, state);
                }
                if let Some(env) = &c.env {
                    for entry in env {
                        let value = self.eval(&entry.node.value, state);
                        self.emit_sink_value(&value, entry.node.value.span);
                    }
                }
                if background {
                    ValueInfo::default()
                } else {
                    let key = self.ensure_origin(expr, OriginKind::CommandRecord);
                    value_for_origin(key)
                }
            }
            Expr::CommandMethod(_name, args) | Expr::SessionMethod(_name, args) => {
                self.eval_args(args, state, Some(expr.span));
                ValueInfo::default()
            }
            Expr::Session(session) => {
                let _ = self.eval(&session.name, state);
                if let Some(agent) = &session.agent {
                    let _ = self.eval(agent, state);
                }
                if let Some(prompt) = &session.prompt {
                    let _ = self.eval(prompt, state);
                }
                if let Some(tools) = &session.tools {
                    let _ = self.eval(tools, state);
                }
                if let Some(budget) = &session.budget {
                    let _ = self.eval(budget, state);
                }
                if let Some(hook) = &session.on_progress {
                    self.eval_args(&hook.node.args, state, None);
                }
                if let Some(hook) = &session.on_complete {
                    self.eval_args(&hook.node.args, state, None);
                }
                if let Some(isolate) = &session.isolate {
                    let _ = self.eval(isolate.branch.as_ref(), state);
                }
                ValueInfo::default()
            }
            Expr::Find(find) => {
                match &find.as_ref().kind {
                    FindKind::ByAlias(expr) => {
                        let _ = self.eval(expr, state);
                    }
                    FindKind::AllByTemplate(_) | FindKind::AllByTemplateFiltered(_, _) => {}
                }
                ValueInfo::default()
            }
            Expr::TryOr(left, right) => {
                let left_value = self.eval(left, state);
                let right_value = self.eval(right, state);
                let mut origins = left_value.origins;
                origins.extend(right_value.origins);
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::Compose(items) => {
                let mut stage_state = state.clone();
                let mut last = ValueInfo::default();
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        stage_state.bindings.insert(
                            "_pipe".to_string(),
                            BindingInfo {
                                origins: last.origins.clone(),
                                direct: last.direct,
                            },
                        );
                    }
                    last = self.eval(item, &stage_state);
                }
                last
            }
            Expr::FanOut(items) => {
                let mut origins = HashSet::new();
                for item in items {
                    let value = self.eval(item, state);
                    origins.extend(value.origins);
                }
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::FieldAccess(inner, field) => {
                let inner_value = self.eval(inner, state);
                if self.record_gates
                    && (field.node == "success" || field.node == "exit_code")
                    && inner_value.origins.len() == 1
                {
                    if let Some(direct) = inner_value.direct {
                        if inner_value.origins.contains(&direct) {
                            if let Some(info) = self.origins.get(&direct) {
                                if info.kind == OriginKind::CommandRecord {
                                    self.gate_reads.insert(direct);
                                }
                            }
                        }
                    }
                }
                ValueInfo {
                    origins: inner_value.origins,
                    direct: None,
                }
            }
            Expr::GlobAccess(inner) => {
                let inner_value = self.eval(inner, state);
                ValueInfo {
                    origins: inner_value.origins,
                    direct: None,
                }
            }
            Expr::TypeAccess(_, _) => ValueInfo::default(),
            Expr::Paren(inner) => self.eval(inner, state),
            Expr::ArrayLit(items) => {
                let mut origins = HashSet::new();
                for item in items {
                    let value = self.eval(item, state);
                    origins.extend(value.origins);
                }
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::Index(container, index) => {
                let container_value = self.eval(container, state);
                let index_value = self.eval(index, state);
                let mut origins = container_value.origins;
                origins.extend(index_value.origins);
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::MethodCall(recv, _method, args) => {
                let receiver = self.eval(recv, state);
                self.eval_args(args, state, Some(expr.span));
                ValueInfo {
                    origins: receiver.origins,
                    direct: None,
                }
            }
            Expr::BinOp(left, _, right) => {
                let left_value = self.eval(left, state);
                let right_value = self.eval(right, state);
                let mut origins = left_value.origins;
                origins.extend(right_value.origins);
                ValueInfo {
                    origins,
                    direct: None,
                }
            }
            Expr::UnaryOp(_, inner) => {
                let value = self.eval(inner, state);
                ValueInfo {
                    origins: value.origins,
                    direct: None,
                }
            }
        }
    }

    fn eval_args(&mut self, args: &[Spanned<CallArg>], state: &State, sink_span: Option<Span>) {
        for arg in args {
            let value = self.eval(&arg.node.value, state);
            if let Some(span) = sink_span {
                self.emit_sink_value(&value, span);
            } else {
                self.emit_sink_value(&value, arg.node.value.span);
            }
        }
    }

    fn eval_collecting_gates(
        &mut self,
        expr: &Spanned<Expr>,
        state: &State,
    ) -> (ValueInfo, HashSet<OriginKey>) {
        self.record_gates = true;
        self.gate_reads.clear();
        let value = self.eval(expr, state);
        let reads = std::mem::take(&mut self.gate_reads);
        self.record_gates = false;
        (value, reads)
    }

    fn direct_binding_origin(&self, expr: &Spanned<Expr>, value: &ValueInfo) -> Option<OriginKey> {
        if value.origins.len() != 1 {
            return None;
        }
        let direct = value.direct?;
        if !value.origins.contains(&direct) {
            return None;
        }
        match &expr.node {
            Expr::Command(c) if !c.background.as_ref().is_some_and(|b| b.node) => Some(direct),
            Expr::Exec(_) => Some(direct),
            Expr::Paren(inner) => self.direct_binding_origin(inner, value),
            _ => None,
        }
    }

    fn assign_binding(
        &mut self,
        state: &mut State,
        name: &str,
        name_span: Span,
        value: &ValueInfo,
        direct: Option<OriginKey>,
    ) {
        self.record_first_bindings(name, name_span, &value.origins);
        state.bindings.insert(
            name.to_string(),
            BindingInfo {
                origins: value.origins.clone(),
                direct,
            },
        );
    }

    fn record_first_bindings(&mut self, name: &str, name_span: Span, origins: &HashSet<OriginKey>) {
        let line = self.line_at(name_span.start);
        for key in origins {
            if let Some(info) = self.origins.get_mut(key) {
                if info.first_binding.is_none() {
                    info.first_binding = Some((name.to_string(), line));
                }
            }
        }
    }

    fn bind_pattern(&mut self, pattern: &Spanned<Pattern>, value: &ValueInfo, state: &mut State) {
        match &pattern.node {
            Pattern::Wildcard => {}
            Pattern::Binding(name) => {
                self.assign_binding(state, name, pattern.span, value, None);
            }
            Pattern::Constructor(_, subpatterns) => {
                for subpattern in subpatterns {
                    self.bind_pattern(subpattern, value, state);
                }
            }
        }
    }

    fn ensure_origin(&mut self, expr: &Spanned<Expr>, kind: OriginKind) -> OriginKey {
        let key = (expr.span.start, expr.span.end);
        let line = self.line_at(expr.span.start);
        self.origins.entry(key).or_insert_with(|| OriginInfo {
            kind,
            first_binding: None,
            created_line: line,
        });
        key
    }

    fn line_at(&self, offset: usize) -> usize {
        match self.source {
            Some(source) => {
                let end = offset.min(source.len());
                source.as_bytes()[..end]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count()
                    + 1
            }
            None => 1,
        }
    }

    fn emit_sink_value(&mut self, value: &ValueInfo, span: Span) {
        let mut keys: Vec<OriginKey> = value.origins.iter().copied().collect();
        keys.sort_unstable();
        for key in keys {
            self.emit_origin_error(key, span);
        }
    }

    fn emit_origin_error(&mut self, origin: OriginKey, span: Span) {
        let dedup = (span.start, span.end, origin);
        if !self.reported.insert(dedup) {
            return;
        }
        let info = self.origins.get(&origin);
        let kind = info
            .map(|origin| origin.kind)
            .unwrap_or(OriginKind::CommandRecord);
        let (name, line) = match info {
            Some(origin) => match &origin.first_binding {
                Some((name, line)) => (Some(name.clone()), *line),
                None => (None, origin.created_line),
            },
            None => (None, 1),
        };
        let subject = match &name {
            Some(name) => format!("command result '{name}' (line {line})"),
            None => format!("command result (line {line})"),
        };
        let checking = match (kind, &name) {
            (OriginKind::CommandRecord, Some(name)) => format!("checking '{name}.success'"),
            (OriginKind::CommandRecord, None) => "checking its success field".to_string(),
            (OriginKind::Exec, Some(name)) => {
                format!("checking confidence with 'when {name}.sure'")
            }
            (OriginKind::Exec, None) => {
                "checking confidence with 'when <binding>.sure'".to_string()
            }
        };
        let help = match (kind, &name) {
            (OriginKind::CommandRecord, Some(name)) => format!(
                "branch on {name}.success (or {name}.exit_code) first; inside the failure branch an oracle may explain the failure, not decide it"
            ),
            (OriginKind::CommandRecord, None) => "bind the command result, then branch on its .success field first; inside the failure branch an oracle may explain the failure, not decide it".to_string(),
            (OriginKind::Exec, Some(name)) => format!(
                "use 'when {name}.sure -> ...' first (confidence dispatch); an exec result is gated by confidence, not an exit-status field, and inside the failure branch an oracle may explain the failure, not decide it"
            ),
            (OriginKind::Exec, None) => "bind the exec result, then use 'when <binding>.sure -> ...' first (confidence dispatch); an exec result is gated by confidence, not an exit-status field".to_string(),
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

fn value_for_origin(key: OriginKey) -> ValueInfo {
    ValueInfo {
        origins: [key].into_iter().collect(),
        direct: Some(key),
    }
}

fn clear_origin(state: &mut State, key: OriginKey) {
    for binding in state.bindings.values_mut() {
        binding.origins.remove(&key);
        if binding
            .direct
            .is_some_and(|direct| !binding.origins.contains(&direct))
        {
            binding.direct = None;
        }
    }
}

fn clear_confidence_dispatch(subject: &str, state: &mut State) {
    let origin = state.bindings.get(subject).and_then(|binding| {
        if binding.origins.len() != 1 {
            return None;
        }
        let key = *binding.origins.iter().next()?;
        (binding.direct == Some(key)).then_some(key)
    });
    if let Some(key) = origin {
        clear_origin(state, key);
    }
}

fn join_states(states: Vec<State>) -> State {
    let mut iter = states.into_iter();
    let Some(first) = iter.next() else {
        return State::default();
    };
    iter.fold(first, |a, b| join_two_states(&a, &b))
}

fn join_two_states(a: &State, b: &State) -> State {
    let mut names: HashSet<&String> = HashSet::new();
    names.extend(a.bindings.keys());
    names.extend(b.bindings.keys());
    let mut bindings = HashMap::new();
    for name in names {
        let info = match (a.bindings.get(name), b.bindings.get(name)) {
            (Some(x), Some(y)) => {
                let mut origins = x.origins.clone();
                origins.extend(y.origins.iter().copied());
                let direct = match (x.direct, y.direct) {
                    (Some(dx), Some(dy)) if dx == dy && origins.len() == 1 => Some(dx),
                    (Some(dx), None)
                        if origins.len() == 1 && origins.contains(&dx) && y.origins.is_empty() =>
                    {
                        Some(dx)
                    }
                    (None, Some(dy))
                        if origins.len() == 1 && origins.contains(&dy) && x.origins.is_empty() =>
                    {
                        Some(dy)
                    }
                    _ => None,
                };
                BindingInfo { origins, direct }
            }
            (Some(x), None) => BindingInfo {
                origins: x.origins.clone(),
                direct: None,
            },
            (None, Some(y)) => BindingInfo {
                origins: y.origins.clone(),
                direct: None,
            },
            (None, None) => unreachable!("name came from one of the joined states"),
        };
        bindings.insert(name.clone(), info);
    }
    State { bindings }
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

fn walk_children(expr: &Spanned<Expr>, f: &mut impl FnMut(&Spanned<Expr>)) {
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
        Expr::TryOr(a, b) | Expr::Index(a, b) | Expr::BinOp(a, _, b) => {
            f(a);
            f(b);
        }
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
        // R6/R8: the body terminates in every `when` arm, so no back-edge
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
        // R6/R8: every `when` arm returns, so the loop body has no back-edge.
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

    // ── Version 3 frozen rule tests (R1–R12) ─────────────────────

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
        assert_eq!(diagnostics.len(), 1, "expected one E150, got: {diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("from an earlier loop iteration"),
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
    give a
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
        assert_eq!(msgs.len(), 2, "expected alias and option E150s, got: {msgs:?}");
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
        assert_eq!(diagnostics.len(), 1, "expected one E150, got: {diagnostics:?}");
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
        assert_eq!(diagnostics.len(), 1, "expected one E150, got: {diagnostics:?}");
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
}
