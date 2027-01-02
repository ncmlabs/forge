// FORGE AST node definitions (v3)
// All types derive Debug, Clone. Every node carries Span info via Spanned<T>.

// ── Span ──────────────────────────────────────────────────────

/// Byte-offset span in source text, for error reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// A node paired with its source location.
#[derive(Debug, Clone)]
pub struct Spanned<T> {
    pub node: T,
    pub span: Span,
}

impl<T> Spanned<T> {
    pub fn new(node: T, span: Span) -> Self {
        Self { node, span }
    }
}

// ── Program ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Program {
    pub boundary: Option<Spanned<BoundaryDirective>>,
    pub items: Vec<Spanned<TopLevel>>,
}

/// One body in a program, with the declaration that owns it. `TaskIs` is an
/// expression body (a task has either `do` or `is`), included so the command
/// gate sees every body in declaration order.
#[derive(Clone, Copy)]
pub enum StatementBody<'a> {
    Task(&'a TaskDecl, &'a [Spanned<Stmt>]),
    TaskIfFails(&'a TaskDecl, &'a [Spanned<Stmt>]),
    TaskIs(&'a TaskDecl, &'a Spanned<Expr>),
    Pure(&'a PureDecl),
    FlowStage(&'a FlowDecl, &'a Spanned<StageDecl>),
    AgentHandler(&'a AgentDecl, &'a Spanned<OnHandler>),
    AgentStuck(&'a AgentDecl, &'a [Spanned<Stmt>]),
    Endpoint(&'a EndpointDecl),
    FnMain(&'a FnMainDecl),
}

impl<'a> StatementBody<'a> {
    /// The statement list of a statement body. Panics for `TaskIs`.
    pub fn stmts(self) -> &'a [Spanned<Stmt>] {
        match self {
            Self::Task(_, stmts) | Self::TaskIfFails(_, stmts) | Self::AgentStuck(_, stmts) => {
                stmts
            }
            Self::Pure(d) => &d.body,
            Self::FlowStage(_, stage) => &stage.node.body,
            Self::AgentHandler(_, handler) => &handler.node.body,
            Self::Endpoint(d) => &d.body,
            Self::FnMain(d) => &d.body,
            Self::TaskIs(..) => panic!("task `is` body has no statements"),
        }
    }
}

/// Visit every body in a program in declaration order: task `do`/`if fails`,
/// pure functions, flow stages, agent handlers and `if stuck`, endpoints,
/// `fn main`, plus a task's `is` expression body.
pub fn for_each_stmt_body<'a>(program: &'a Program, mut f: impl FnMut(StatementBody<'a>)) {
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                match &d.body.node {
                    TaskBody::Do(stmts) => f(StatementBody::Task(d, stmts)),
                    TaskBody::Is(expr) => f(StatementBody::TaskIs(d, expr)),
                }
                if let Some(stmts) = &d.if_fails {
                    f(StatementBody::TaskIfFails(d, stmts));
                }
            }
            TopLevel::Pure(d) => f(StatementBody::Pure(d)),
            TopLevel::Flow(d) => {
                for stage in &d.stages {
                    f(StatementBody::FlowStage(d, stage));
                }
            }
            TopLevel::Agent(d) => {
                for handler in &d.handlers {
                    f(StatementBody::AgentHandler(d, handler));
                }
                if let Some(stuck) = &d.stuck_policy {
                    f(StatementBody::AgentStuck(d, &stuck.node.body));
                }
            }
            TopLevel::Endpoint(d) => f(StatementBody::Endpoint(d)),
            TopLevel::FnMain(d) => f(StatementBody::FnMain(d)),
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
}

// ── Top-level declarations ────────────────────────────────────

#[derive(Debug, Clone)]
pub enum TopLevel {
    Use(UseDecl),
    Task(TaskDecl),
    Pure(PureDecl),
    Flow(FlowDecl),
    Agent(Box<AgentDecl>),
    Pool(PoolDecl),
    Warden(WardenDecl),
    Contract(ContractDecl),
    System(SystemDecl),
    Event(EventDecl),
    States(StatesDecl),
    Endpoint(EndpointDecl),
    TypeDef(TypeDefDecl),
    FnMain(FnMainDecl),
    Import(ImportDecl),
}

// ── Boundary directive ────────────────────────────────────────

/// File-level boundary: `#! boundary: server|client|shared`
#[derive(Debug, Clone)]
pub struct BoundaryDirective {
    pub kind: Spanned<BoundaryKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryKind {
    Server,
    Client,
    Shared,
}

// ── use ───────────────────────────────────────────────────────

/// `use` declaration: a list of dot-separated capability paths.
#[derive(Debug, Clone)]
pub struct UseDecl {
    pub capabilities: Vec<Spanned<String>>,
}

// ── task ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct TaskDecl {
    pub name: Spanned<String>,
    pub needs: Vec<Spanned<Param>>,
    pub gives: Option<Spanned<OutputType>>,
    pub body: Spanned<TaskBody>,
    pub if_fails: Option<Vec<Spanned<Stmt>>>,
}

#[derive(Debug, Clone)]
pub enum TaskBody {
    Do(Vec<Spanned<Stmt>>),
    Is(Box<Spanned<Expr>>),
}

// ── pure ──────────────────────────────────────────────────────

/// Deterministic function — no LLM, no side effects, compile-enforced.
#[derive(Debug, Clone)]
pub struct PureDecl {
    pub name: Spanned<String>,
    pub needs: Vec<Spanned<Param>>,
    pub gives: Option<Spanned<OutputType>>,
    pub body: Vec<Spanned<Stmt>>,
}

// ── event ─────────────────────────────────────────────────────

/// Typed broadcast stream declaration.
#[derive(Debug, Clone)]
pub struct EventDecl {
    pub name: Spanned<String>,
    pub fields: Vec<Spanned<FieldDef>>,
}

/// Reserved warden lifecycle events: the runtime publishes them, so programs
/// cannot declare or emit them. Field order is the publication order.
pub const RESERVED_EVENT_FIELDS: &[(&str, &[(&str, TypeName)])] = &[
    (
        "WardenRestarted",
        &[
            ("warden_name", TypeName::Text),
            ("agent_name", TypeName::Text),
            ("instance_id", TypeName::Text),
            ("previous_instance_id", TypeName::Text),
            ("attempt", TypeName::Number),
            ("cause", TypeName::Text),
            ("retry_count", TypeName::Number),
        ],
    ),
    (
        "WardenEscalated",
        &[
            ("warden_name", TypeName::Text),
            ("agent_name", TypeName::Text),
            ("instance_id", TypeName::Text),
            ("attempt", TypeName::Number),
            ("cause", TypeName::Text),
            ("retry_count", TypeName::Number),
            ("terminal", TypeName::Bool),
        ],
    ),
];

/// Schema fields for a reserved warden event, or `None` for an ordinary name.
pub fn reserved_event_fields(name: &str) -> Option<&'static [(&'static str, TypeName)]> {
    RESERVED_EVENT_FIELDS
        .iter()
        .find(|(event, _)| *event == name)
        .map(|(_, fields)| *fields)
}

/// Fields the runtime publishes for `ApprovalResponse` from the approval
/// webhook (`src/runtime/http_server.rs`).
pub const APPROVAL_RESPONSE_RUNTIME_FIELDS: &[(&str, TypeName)] = &[
    ("request_id", TypeName::Text),
    ("approved", TypeName::Bool),
    ("comment", TypeName::Text),
];

/// Whether a schedule dispatches its own name as a spawn event.
pub fn schedule_spawns(schedule: &ScheduleField) -> bool {
    schedule
        .mode
        .as_ref()
        .is_none_or(|mode| mode.node == ScheduleMode::Spawn)
}

/// Names of schedules that dispatch in spawn mode. The runtime treats an
/// omitted mode as spawn (`src/runtime/wake_service.rs`).
pub fn spawn_schedule_names(program: &Program) -> std::collections::HashSet<&str> {
    program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent),
            _ => None,
        })
        .flat_map(|agent| {
            agent
                .schedules
                .iter()
                .filter(|schedule| schedule_spawns(&schedule.node))
                .map(|schedule| schedule.node.name.node.as_str())
        })
        .collect()
}

/// Fields the runtime itself adds to an event payload, beyond the event
/// declaration: `prompt: Text` for a schedule's spawn event and the approval
/// webhook's fields for `ApprovalResponse`. The `event` declaration stays the
/// contract for every other field.
pub fn runtime_event_fields(
    event: &str,
    spawn_schedules: &std::collections::HashSet<&str>,
) -> Vec<(&'static str, TypeName)> {
    let mut fields = Vec::new();
    if spawn_schedules.contains(event) {
        fields.push(("prompt", TypeName::Text));
    }
    if event == "ApprovalResponse" {
        fields.extend(APPROVAL_RESPONSE_RUNTIME_FIELDS.iter().cloned());
    }
    fields
}

/// Event-bus positional argument name (`arg0`, `arg1`, ...).
pub fn is_event_arg_name(name: &str) -> bool {
    name.strip_prefix("arg")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Pool positional argument name (`arg_0`, `arg_1`, ...).
pub fn is_pool_arg_name(name: &str) -> bool {
    name.strip_prefix("arg_")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The handler an agent dispatches for `event`: the first declaration whose
/// event matches, as `AgentProcess::dispatch` selects it.
pub fn handler_for_event<'a>(agent: &'a AgentDecl, event: &str) -> Option<&'a OnHandler> {
    agent
        .handlers
        .iter()
        .find(|handler| handler.node.event.node == event)
        .map(|handler| &handler.node)
}

/// The declared event named `event` in `program`, when visible.
pub fn declared_event<'a>(program: &'a Program, event: &str) -> Option<&'a EventDecl> {
    program.items.iter().find_map(|item| match &item.node {
        TopLevel::Event(decl) if decl.name.node == event => Some(decl),
        _ => None,
    })
}

/// Ordered names a pool call's positional arguments stand for: a declared
/// event's fields in declaration order, also when the handler declares
/// parameters; otherwise the handler's parameters in order.
pub fn positional_handler_names<'a>(
    event: Option<&'a EventDecl>,
    params: &'a [Spanned<Param>],
) -> Vec<&'a str> {
    match event {
        Some(event) => event
            .fields
            .iter()
            .map(|field| field.node.name.as_str())
            .collect(),
        None => params
            .iter()
            .map(|param| param.node.name.as_str())
            .collect(),
    }
}

/// `Some((expected, given))` when a handler with declared parameters receives
/// a different number of positional arguments from the names above. A handler
/// without parameters accepts any count as `arg_N` bindings.
pub fn handler_param_mismatch(
    event: Option<&EventDecl>,
    params: &[Spanned<Param>],
    given: usize,
) -> Option<(usize, usize)> {
    if params.is_empty() {
        return None;
    }
    let expected = positional_handler_names(event, params).len();
    (expected != given).then_some((expected, given))
}

/// Error text shared by `forge check` and the runtime for a wrong argument
/// count on a handler with declared parameters.
pub fn handler_param_mismatch_message(event: &str, expected: usize, given: usize) -> String {
    let noun = if expected == 1 {
        "argument"
    } else {
        "arguments"
    };
    format!("handler '{event}': expected {expected} {noun}, got {given}")
}

/// Named typed field — used in events, type defs, and memory blocks.
#[derive(Debug, Clone)]
pub struct FieldDef {
    pub name: String,
    pub type_name: Spanned<TypeName>,
}

// ── states ────────────────────────────────────────────────────

/// Lifecycle state machine declaration.
#[derive(Debug, Clone)]
pub struct StatesDecl {
    pub name: Spanned<String>,
    pub transitions: Vec<Spanned<StateTransition>>,
}

#[derive(Debug, Clone)]
pub struct StateTransition {
    pub from: Spanned<String>,
    pub to: Spanned<String>,
    pub condition: Option<Spanned<Expr>>,
}

// ── type ──────────────────────────────────────────────────────

/// Record type definition (for shared boundary types).
#[derive(Debug, Clone)]
pub struct TypeDefDecl {
    pub name: Spanned<String>,
    pub fields: Vec<Spanned<FieldDef>>,
}

// ── endpoint ──────────────────────────────────────────────────

/// Server entry point declaration.
#[derive(Debug, Clone)]
pub struct EndpointDecl {
    pub name: Spanned<String>,
    pub params: Vec<Spanned<Param>>,
    pub return_type: Option<Spanned<OutputType>>,
    pub body: Vec<Spanned<Stmt>>,
}

// ── flow ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct FlowDecl {
    pub name: Spanned<String>,
    pub needs: Vec<Spanned<Param>>,
    pub gives: Option<Spanned<OutputType>>,
    pub stages: Vec<Spanned<StageDecl>>,
}

#[derive(Debug, Clone)]
pub struct StageDecl {
    pub name: Spanned<String>,
    pub needs: Vec<Spanned<NeedsRef>>,
    pub body: Vec<Spanned<Stmt>>,
}

/// Reference to a previous stage's output: `stage.field` or `stage.*`.
#[derive(Debug, Clone)]
pub struct NeedsRef {
    pub stage: String,
    pub field: NeedsRefField,
}

#[derive(Debug, Clone)]
pub enum NeedsRefField {
    Named(String),
    Glob,
}

// ── agent ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AgentDecl {
    pub exportable: bool,
    pub name: Spanned<String>,
    pub lifecycle: Option<Spanned<String>>,
    pub memory: Vec<Spanned<FieldDef>>,
    pub memory_persistent: bool,
    pub knowledge: Option<Spanned<KnowledgeDecl>>,
    /// Per-agent skill allow-list (issue #363 / T9.2). Empty = unrestricted.
    /// Patterns are dotted skill paths, optionally suffixed with `.*` for
    /// single-segment glob (e.g. `skill.github.*` matches `skill.github.create_pr`
    /// but not `skill.github.foo.bar`). The allows_checker pass enforces this
    /// against `skill.X.Y(...)` call sites in handler bodies.
    pub allows: Vec<Spanned<String>>,
    pub timers: Vec<Spanned<TimerField>>,
    pub schedules: Vec<Spanned<ScheduleField>>,
    pub correlates: Vec<Spanned<CorrelateField>>,
    pub webhooks: Vec<Spanned<WebhookField>>,
    pub subscriptions: Vec<Spanned<SubscribeDecl>>,
    pub warden_override: Vec<Spanned<WardPolicy>>,
    pub handlers: Vec<Spanned<OnHandler>>,
    pub stuck_policy: Option<Spanned<StuckPolicy>>,
}

// ── knowledge ────────────────────────────────────────────────

/// Persistent searchable knowledge store declaration inside an agent.
#[derive(Debug, Clone)]
pub struct KnowledgeDecl {
    pub store_path: Spanned<Expr>,
    /// Optional repo / project scope (issue #359 / T8.4). When present, the
    /// runtime resolves persistence to `{store_path}/{project_id}/knowledge.json`
    /// and filters recall to that project. T8.5 threads the per-repo slug into
    /// this slot.
    pub project_id: Option<Spanned<Expr>>,
    pub max_entries: Option<Spanned<f64>>,
    pub retention: Option<Spanned<Duration>>,
    pub imports: Vec<Spanned<String>>,
}

/// Import declaration: `import knowledge from "pkg.forgepkg.json" as name`
#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub layers: Vec<Spanned<ImportLayer>>,
    pub source: Spanned<Expr>,
    pub alias: Spanned<String>,
}

#[derive(Debug, Clone)]
pub enum ImportLayer {
    Knowledge,
    Memory,
    Config,
}

/// Source for a `learn` statement.
#[derive(Debug, Clone)]
pub enum LearnSource {
    /// `learn "fact"`
    Direct(Spanned<Expr>),
    /// `learn from interaction(question, answer, confidence)`
    FromInteraction(Vec<Spanned<CallArg>>),
    /// `learn from document("path")`
    FromDocument(Spanned<Expr>),
}

/// Timer declaration inside an agent.
#[derive(Debug, Clone)]
pub struct TimerField {
    pub name: Spanned<String>,
    pub duration: Spanned<Duration>,
}

/// Schedule declaration inside an agent — durable, cross-session wall-clock trigger.
/// All option fields are `Option` so the checker can report missing required options
/// with span-annotated errors (the parser is deliberately liberal).
#[derive(Debug, Clone)]
pub struct ScheduleField {
    pub name: Spanned<String>,
    pub when: Option<Spanned<WhenExpr>>,
    pub mode: Option<Spanned<ScheduleMode>>,
    pub prompt: Option<Spanned<Expr>>,
    pub emit: Option<Spanned<String>>,
    pub precision: Option<Spanned<Precision>>,
    /// Option names that were specified more than once inside this block.
    /// Populated by the parser; the checker consumes to emit duplicate-option errors.
    pub duplicates: Vec<Spanned<String>>,
}

#[derive(Debug, Clone)]
pub enum WhenExpr {
    DailyAt(TimeOfDay),
    Every(Duration),
    Cron(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeOfDay {
    pub hour: u8,
    pub minute: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleMode {
    Spawn,
    Wake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precision {
    High,
}

/// Correlate declaration inside an agent — event-to-session routing via a
/// persisted correlation key. Peer to `ScheduleField`; parser stays liberal
/// so the checker owns semantic errors.
#[derive(Debug, Clone)]
pub struct CorrelateField {
    pub event_type: Spanned<String>,
    pub field_name: Spanned<String>,
    pub mode: Option<Spanned<ScheduleMode>>,
    pub emit: Option<Spanned<String>>,
    pub duplicates: Vec<Spanned<String>>,
}

/// Webhook trigger declaration — HMAC-verified inbound HTTP wake source
/// (issue #335). Peer to `CorrelateField`; parser stays liberal so the
/// checker owns semantic errors. Runtime wiring in `WebhookDriver`.
#[derive(Debug, Clone)]
pub struct WebhookField {
    pub name: Spanned<String>,
    pub mode: Option<Spanned<ScheduleMode>>,
    pub emit: Option<Spanned<String>>,
    pub duplicates: Vec<Spanned<String>>,
}

/// Event subscription inside an agent.
#[derive(Debug, Clone)]
pub struct SubscribeDecl {
    pub event_name: Spanned<String>,
    pub filter: Option<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct OnHandler {
    pub event: Spanned<String>,
    pub params: Vec<Spanned<Param>>,
    pub payload_type: Option<Spanned<TypeName>>,
    pub requires: Vec<Spanned<RequiresClause>>,
    pub body: Vec<Spanned<Stmt>>,
}

/// Precondition guard on a handler.
#[derive(Debug, Clone)]
pub struct RequiresClause {
    pub condition: Spanned<Expr>,
    pub on_fail: Option<Spanned<FailPolicy>>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum FailPolicy {
    Silent,
    Give(Spanned<Expr>),
    Log,
    Escalate,
    Crash,
}

#[derive(Debug, Clone)]
pub struct StuckPolicy {
    pub turns: Option<u64>,
    pub body: Vec<Spanned<Stmt>>,
}

// ── pool ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PoolDecl {
    pub name: Spanned<String>,
    pub worker_type: Spanned<String>,
    pub worker_count: Spanned<f64>,
    pub strategy: Spanned<PoolStrategy>,
    pub timeout: Option<Spanned<Duration>>,
    pub fallback: Option<Spanned<String>>,
}

#[derive(Debug, Clone)]
pub enum PoolStrategy {
    Fastest,
    All,
    Majority,
    Quorum(f64),
    First(f64),
}

#[derive(Debug, Clone)]
pub struct Duration {
    pub value: u64,
    pub unit: DurationUnit,
}

impl Duration {
    pub fn to_std(&self) -> std::time::Duration {
        match self.unit {
            DurationUnit::Seconds => std::time::Duration::from_secs(self.value),
            DurationUnit::Minutes => std::time::Duration::from_secs(self.value * 60),
            DurationUnit::Hours => std::time::Duration::from_secs(self.value * 3600),
            DurationUnit::Days => std::time::Duration::from_secs(self.value * 86400),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DurationUnit {
    Seconds,
    Minutes,
    Hours,
    Days,
}

// ── warden ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct WardenDecl {
    pub name: Spanned<String>,
    pub manages: Vec<Spanned<String>>,
    pub policies: Vec<Spanned<WardPolicy>>,
    pub max_retries: Option<Spanned<MaxRetries>>,
}

#[derive(Debug, Clone)]
pub struct WardPolicy {
    pub failure_type: Spanned<FailureType>,
    pub response: Spanned<WardResponse>,
    pub scope: Spanned<WardScope>,
    pub after_clauses: Vec<Spanned<AfterClause>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureType {
    Stuck,
    Crash,
    Hallucination,
    Contradiction,
    Budget,
    Timeout,
}

impl FailureType {
    pub fn as_str(&self) -> &'static str {
        match self {
            FailureType::Stuck => "stuck",
            FailureType::Crash => "crash",
            FailureType::Hallucination => "hallucination",
            FailureType::Contradiction => "contradiction",
            FailureType::Budget => "budget",
            FailureType::Timeout => "timeout",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WardResponse {
    Nudge,
    Downgrade,
    Restart,
    Replace,
    Escalate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WardScope {
    This,
    Downstream,
    All,
}

#[derive(Debug, Clone)]
pub struct AfterClause {
    pub count: u64,
    pub response: Spanned<WardResponse>,
}

#[derive(Debug, Clone)]
pub struct MaxRetries {
    pub count: u64,
    pub window: Spanned<Duration>,
}

// ── contract ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ContractDecl {
    pub name: Spanned<String>,
    pub methods: Vec<Spanned<CanSignature>>,
}

#[derive(Debug, Clone)]
pub struct CanSignature {
    pub name: String,
    pub params: Vec<Spanned<Param>>,
    pub return_type: Spanned<TypeName>,
}

// ── system ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SystemDecl {
    pub name: Spanned<String>,
    pub bindings: Vec<Spanned<SystemBinding>>,
    pub wiring: Vec<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct SystemBinding {
    pub alias: String,
    pub target: String,
}

// ── fn main ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct FnMainDecl {
    pub body: Vec<Spanned<Stmt>>,
}

// ── Shared types ──────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub type_name: Spanned<TypeName>,
}

/// Output type: `Text or Failure` becomes multiple entries.
#[derive(Debug, Clone)]
pub struct OutputType {
    pub types: Vec<Spanned<TypeName>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeName {
    Text,
    Number,
    Bool,
    Results,
    Report,
    Intent,
    Summary,
    Failure,
    Classification,
    Conversation,
    Profile,
    SearchResults,
    Request,
    Response,
    Headers,
    AgentResult,
    Custom(String),
    /// Array type: `Text[9]` = Array(Text, Some(9)), `Player[]` = Array(Custom("Player"), None)
    Array(Box<TypeName>, Option<usize>),
}

// ── Expressions ───────────────────────────────────────────────

pub enum Expr {
    /// Number literal: `42`, `0.95`
    NumberLit(f64),
    /// Boolean literal: `true`, `false`
    BoolLit(bool),
    /// Identifier: `x`, `result`, `greet`
    Ident(String),
    /// Template string: `"hello {name}"`
    Template(Vec<Spanned<TemplatePart>>),
    /// Function/task call: `classify_intent(message)`
    Call(CallExpr),
    /// Constructor: `Failure("msg", retry: true)`
    Constructor(ConstructorExpr),
    /// `reason "prompt"` or `reason "prompt" for <phase>` (#361)
    Reason(ReasonExpr),
    /// `classify expr into ["a", "b"]` or `... for <phase>` (#361)
    Classify(ClassifyExpr),
    /// `search "query"`
    Search(Box<Spanned<Expr>>),
    /// `recall "query"` — retrieve from agent knowledge store
    Recall(Box<Spanned<Expr>>),
    /// `exec "command"` — direct CLI execution, returns uncertain<Text>
    Exec(Box<Spanned<Expr>>),
    /// `command "cmd" [in "dir"] [timeout 60s] [background true]`
    Command(CommandExpr),
    /// `command.status(handle)` / `command.output(handle)` / `command.cancel(handle)`
    CommandMethod(Spanned<String>, Vec<Spanned<CallArg>>),
    /// `session.status(id)` — imperative session method call (issue #192)
    SessionMethod(Spanned<String>, Vec<Spanned<CallArg>>),
    /// `session "label" prompt prompt_text agent "claude" ...`
    Session(Box<SessionExpr>),
    /// `find "alias"` / `find all template [where lifecycle == state]`
    Find(Box<FindExpr>),
    /// `try expr or expr`
    TryOr(Box<Spanned<Expr>>, Box<Spanned<Expr>>),
    /// `A >> B >> C` — composition chain
    Compose(Vec<Spanned<Expr>>),
    /// `(A | B | C)` — fan-out parallelism
    FanOut(Vec<Spanned<Expr>>),
    /// `expr.field` — field access
    FieldAccess(Box<Spanned<Expr>>, Spanned<String>),
    /// `expr.*` — glob access
    GlobAccess(Box<Spanned<Expr>>),
    /// `Intent.unknown` — type dot access
    TypeAccess(Spanned<TypeName>, Spanned<String>),
    /// Parenthesized expression
    Paren(Box<Spanned<Expr>>),
    /// Array literal: `[1, 2, 3]`
    ArrayLit(Vec<Spanned<Expr>>),
    /// Indexing: `board[cell]`
    Index(Box<Spanned<Expr>>, Box<Spanned<Expr>>),
    /// Method call: `board.none(empty)`
    MethodCall(Box<Spanned<Expr>>, Spanned<String>, Vec<Spanned<CallArg>>),
    /// Binary operation: `x + y`, `x == y`, `x and y`
    BinOp(Box<Spanned<Expr>>, Spanned<BinOp>, Box<Spanned<Expr>>),
    /// Unary operation: `not x`, `-x`
    UnaryOp(Spanned<UnaryOp>, Box<Spanned<Expr>>),
}

impl std::fmt::Debug for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A `BinOp` chain is left-nested: derived Debug recursed once per
        // term and, pretty-printed, grew quadratically in indent, so
        // `forge parse` on a 10 000-term chain never finished. Print the
        // chain flat instead: first operand, then (operator, right) steps
        // innermost first. Every other variant keeps the derived shape.
        if let Expr::BinOp(..) = self {
            let mut steps: Vec<(&Spanned<BinOp>, &Spanned<Expr>)> = Vec::new();
            let mut cur = self;
            while let Expr::BinOp(left, op, right) = cur {
                steps.push((op, right.as_ref()));
                cur = &left.node;
            }
            steps.reverse();
            // Inline, not pretty-printed: a `steps` list would still print
            // one indented block per term. One line keeps the output linear.
            return write!(f, "BinOpChain(first: {cur:?}, steps: {steps:?})");
        }
        match self {
            Expr::NumberLit(n) => f.debug_tuple("NumberLit").field(n).finish(),
            Expr::BoolLit(b) => f.debug_tuple("BoolLit").field(b).finish(),
            Expr::Ident(name) => f.debug_tuple("Ident").field(name).finish(),
            Expr::Template(parts) => f.debug_tuple("Template").field(parts).finish(),
            Expr::Call(call) => f.debug_tuple("Call").field(call).finish(),
            Expr::Constructor(ctor) => f.debug_tuple("Constructor").field(ctor).finish(),
            Expr::Reason(reason) => f.debug_tuple("Reason").field(reason).finish(),
            Expr::Classify(classify) => f.debug_tuple("Classify").field(classify).finish(),
            Expr::Search(inner) => f.debug_tuple("Search").field(inner).finish(),
            Expr::Recall(inner) => f.debug_tuple("Recall").field(inner).finish(),
            Expr::Exec(inner) => f.debug_tuple("Exec").field(inner).finish(),
            Expr::Command(command) => f.debug_tuple("Command").field(command).finish(),
            Expr::CommandMethod(method, args) => f
                .debug_tuple("CommandMethod")
                .field(method)
                .field(args)
                .finish(),
            Expr::SessionMethod(method, args) => f
                .debug_tuple("SessionMethod")
                .field(method)
                .field(args)
                .finish(),
            Expr::Session(session) => f.debug_tuple("Session").field(session).finish(),
            Expr::Find(find) => f.debug_tuple("Find").field(find).finish(),
            Expr::TryOr(a, b) => f.debug_tuple("TryOr").field(a).field(b).finish(),
            Expr::Compose(parts) => f.debug_tuple("Compose").field(parts).finish(),
            Expr::FanOut(parts) => f.debug_tuple("FanOut").field(parts).finish(),
            Expr::FieldAccess(inner, field) => f
                .debug_tuple("FieldAccess")
                .field(inner)
                .field(field)
                .finish(),
            Expr::GlobAccess(inner) => f.debug_tuple("GlobAccess").field(inner).finish(),
            Expr::TypeAccess(type_name, field) => f
                .debug_tuple("TypeAccess")
                .field(type_name)
                .field(field)
                .finish(),
            Expr::Paren(inner) => f.debug_tuple("Paren").field(inner).finish(),
            Expr::ArrayLit(elems) => f.debug_tuple("ArrayLit").field(elems).finish(),
            Expr::Index(base, index) => f.debug_tuple("Index").field(base).field(index).finish(),
            Expr::MethodCall(inner, method, args) => f
                .debug_tuple("MethodCall")
                .field(inner)
                .field(method)
                .field(args)
                .finish(),
            Expr::BinOp(..) => unreachable!("handled above"),
            Expr::UnaryOp(op, inner) => f.debug_tuple("UnaryOp").field(op).field(inner).finish(),
        }
    }
}

impl Clone for Expr {
    fn clone(&self) -> Self {
        match self {
            Expr::NumberLit(n) => Expr::NumberLit(*n),
            Expr::BoolLit(b) => Expr::BoolLit(*b),
            Expr::Ident(name) => Expr::Ident(name.clone()),
            Expr::Template(parts) => Expr::Template(parts.clone()),
            Expr::Call(call) => Expr::Call(call.clone()),
            Expr::Constructor(ctor) => Expr::Constructor(ctor.clone()),
            Expr::Reason(reason) => Expr::Reason(reason.clone()),
            Expr::Classify(classify) => Expr::Classify(classify.clone()),
            Expr::Search(inner) => Expr::Search(inner.clone()),
            Expr::Recall(inner) => Expr::Recall(inner.clone()),
            Expr::Exec(inner) => Expr::Exec(inner.clone()),
            Expr::Command(command) => Expr::Command(command.clone()),
            Expr::CommandMethod(method, args) => Expr::CommandMethod(method.clone(), args.clone()),
            Expr::SessionMethod(method, args) => Expr::SessionMethod(method.clone(), args.clone()),
            Expr::Session(session) => Expr::Session(session.clone()),
            Expr::Find(find) => Expr::Find(find.clone()),
            Expr::TryOr(a, b) => Expr::TryOr(a.clone(), b.clone()),
            Expr::Compose(parts) => Expr::Compose(parts.clone()),
            Expr::FanOut(parts) => Expr::FanOut(parts.clone()),
            Expr::FieldAccess(inner, field) => Expr::FieldAccess(inner.clone(), field.clone()),
            Expr::GlobAccess(inner) => Expr::GlobAccess(inner.clone()),
            Expr::TypeAccess(type_name, field) => {
                Expr::TypeAccess(type_name.clone(), field.clone())
            }
            Expr::Paren(inner) => Expr::Paren(inner.clone()),
            Expr::ArrayLit(elems) => Expr::ArrayLit(elems.clone()),
            Expr::Index(base, index) => Expr::Index(base.clone(), index.clone()),
            Expr::MethodCall(inner, method, args) => {
                Expr::MethodCall(inner.clone(), method.clone(), args.clone())
            }
            Expr::UnaryOp(op, inner) => Expr::UnaryOp(op.clone(), inner.clone()),
            Expr::BinOp(left, op, right) => {
                // Clone the left spine iteratively so a long chain uses no
                // stack per term; keep every node's original span.
                let (first, steps) = binop_chain(left.as_ref());
                let mut inner = first.clone();
                for (span, o, r) in steps {
                    inner = Spanned::new(
                        Expr::BinOp(Box::new(inner), o.clone(), Box::new(r.clone())),
                        span,
                    );
                }
                Expr::BinOp(
                    Box::new(inner),
                    op.clone(),
                    Box::new(right.as_ref().clone()),
                )
            }
        }
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        fn take_binop_children(expr: &mut Expr) -> Option<(Spanned<Expr>, Spanned<Expr>)> {
            let Expr::BinOp(left, _, right) = expr else {
                return None;
            };
            let dummy = || Spanned::new(Expr::NumberLit(0.0), Span { start: 0, end: 0 });
            let l = std::mem::replace(&mut **left, dummy());
            let r = std::mem::replace(&mut **right, dummy());
            Some((l, r))
        }

        let Some((left, right)) = take_binop_children(self) else {
            return;
        };
        let mut pending = vec![left.node, right.node];
        while let Some(mut expr) = pending.pop() {
            if let Some((left, right)) = take_binop_children(&mut expr) {
                pending.push(left.node);
                pending.push(right.node);
            }
            drop(expr);
        }
    }
}

/// Split a left-nested binary-operator chain into its first operand and, in
/// evaluation order (innermost operator first), each step's span, operator
/// and right operand. A non-`BinOp` expression is its own first operand with
/// no steps. Walking the chain once, iteratively, is what lets a chain of
/// any length be folded without one stack frame per term.
/// One step of a `BinOp` chain: its span, operator and right operand.
pub(crate) type BinOpStep<'a> = (Span, &'a Spanned<BinOp>, &'a Spanned<Expr>);

pub(crate) fn binop_chain<'a>(expr: &'a Spanned<Expr>) -> (&'a Spanned<Expr>, Vec<BinOpStep<'a>>) {
    let mut steps: Vec<BinOpStep<'a>> = Vec::new();
    let mut cur = expr;
    while let Expr::BinOp(left, op, right) = &cur.node {
        steps.push((cur.span, op, right));
        cur = left;
    }
    steps.reverse();
    (cur, steps)
}

/// Visit the operands of a left-nested binary-operator chain in evaluation
/// order: the leftmost operand first, then each right operand from the
/// innermost operator outwards. Non-`BinOp` expressions are visited once.
///
/// This avoids one recursive call per term for arbitrarily long chains.
pub(crate) fn walk_binop_operands<'a>(
    expr: &'a Spanned<Expr>,
    f: &mut impl FnMut(&'a Spanned<Expr>),
) {
    let Expr::BinOp(left, _, right) = &expr.node else {
        f(expr);
        return;
    };
    if !matches!(left.node, Expr::BinOp(..)) {
        f(left);
        f(right);
        return;
    }
    let mut rights: Vec<&'a Spanned<Expr>> = Vec::new();
    let mut cur = expr;
    while let Expr::BinOp(left, _, right) = &cur.node {
        rights.push(right);
        cur = left;
    }
    f(cur);
    for right in rights.into_iter().rev() {
        f(right);
    }
}

#[derive(Debug, Clone)]
pub struct CommandExpr {
    pub cmd: Box<Spanned<Expr>>,
    pub working_dir: Option<Box<Spanned<Expr>>>,
    pub timeout: Option<Spanned<Duration>>,
    pub background: Option<Spanned<bool>>,
    pub env: Option<Vec<Spanned<EnvEntry>>>,
}

#[derive(Debug, Clone)]
pub struct SessionExpr {
    pub name: Box<Spanned<Expr>>,
    pub agent: Option<Box<Spanned<Expr>>>,
    pub prompt: Option<Box<Spanned<Expr>>>,
    pub tools: Option<Box<Spanned<Expr>>>,
    pub timeout: Option<Spanned<Duration>>,
    pub budget: Option<Box<Spanned<Expr>>>,
    pub gives: Option<Spanned<TypeName>>,
    pub on_progress: Option<Spanned<SessionHook>>,
    pub on_complete: Option<Spanned<SessionHook>>,
    pub isolate: Option<IsolateConfig>,
}

#[derive(Debug, Clone)]
pub struct SessionHook {
    pub event: Spanned<String>,
    pub args: Vec<Spanned<CallArg>>,
}

#[derive(Debug, Clone)]
pub struct EnvEntry {
    pub key: Spanned<String>,
    pub value: Spanned<Expr>,
}

#[derive(Debug, Clone)]
pub enum TemplatePart {
    Text(String),
    Interp(Box<Spanned<Expr>>),
    /// `{!expr}` — removed in v0.3 (#485). Kept in the AST so the checker can
    /// reject it instead of parsing `{!x}` as `{ !x }`.
    RawInterp(Box<Spanned<Expr>>),
}

#[derive(Debug, Clone)]
pub struct CallExpr {
    pub name: Spanned<String>,
    pub args: Vec<Spanned<CallArg>>,
}

#[derive(Debug, Clone)]
pub struct CallArg {
    pub label: Option<Spanned<String>>,
    pub value: Spanned<Expr>,
}

/// One malformed task, pure or flow call argument, with the span to report.
pub struct CallArgError {
    pub message: String,
    pub span: Span,
}

/// Bind a task, pure or flow call's arguments to its declared parameters.
/// Positional arguments fill parameters in declaration order and must come
/// before any labeled argument; a labeled argument binds by name. Returns each
/// parameter's index into `args`. Shared by the checker and the runtime so
/// both reject the same calls and name the callee and parameter.
pub fn bind_call_args(
    callee: &str,
    params: &[Spanned<Param>],
    args: &[Spanned<CallArg>],
    call_span: Span,
) -> Result<Vec<usize>, Vec<CallArgError>> {
    let parameter_list = || {
        if params.is_empty() {
            "no parameters".to_string()
        } else {
            params
                .iter()
                .map(|param| format!("`{}`", param.node.name))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let mut bound: Vec<Option<usize>> = vec![None; params.len()];
    let mut errors = Vec::new();
    let mut next_positional = 0usize;
    let mut last_label: Option<&Spanned<String>> = None;
    let mut too_many = false;

    for (arg_index, arg) in args.iter().enumerate() {
        match &arg.node.label {
            Some(label) => {
                last_label = Some(label);
                let name = label.node.as_str();
                let Some(param_index) = params.iter().position(|param| param.node.name == name)
                else {
                    errors.push(CallArgError {
                        message: format!(
                            "call to `{callee}`: unknown parameter `{name}` (expected {})",
                            parameter_list()
                        ),
                        span: label.span,
                    });
                    continue;
                };
                if bound[param_index].is_some() {
                    errors.push(CallArgError {
                        message: format!(
                            "call to `{callee}`: parameter `{name}` given more than once"
                        ),
                        span: label.span,
                    });
                } else {
                    bound[param_index] = Some(arg_index);
                }
            }
            None => {
                if let Some(label) = last_label {
                    errors.push(CallArgError {
                        message: format!(
                            "call to `{callee}`: positional argument after labeled argument `{}`",
                            label.node
                        ),
                        span: arg.span,
                    });
                } else if next_positional < params.len() {
                    bound[next_positional] = Some(arg_index);
                    next_positional += 1;
                } else if !too_many {
                    too_many = true;
                    let got = args.len();
                    errors.push(CallArgError {
                        message: if params.is_empty() {
                            format!(
                                "call to `{callee}`: too many arguments: expected no arguments, got {got}"
                            )
                        } else {
                            let expected = params.len();
                            let noun = if expected == 1 {
                                "argument"
                            } else {
                                "arguments"
                            };
                            format!(
                                "call to `{callee}`: too many arguments: expected {expected} {noun} ({}), got {got}",
                                parameter_list()
                            )
                        },
                        span: arg.span,
                    });
                }
            }
        }
    }

    for (param_index, slot) in bound.iter().enumerate() {
        if slot.is_none() {
            let name = &params[param_index].node.name;
            errors.push(CallArgError {
                message: format!("call to `{callee}`: missing argument for parameter `{name}`"),
                span: call_span,
            });
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(bound
        .into_iter()
        .map(|slot| slot.expect("validated argument bound"))
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeArgKind {
    Text,
    WholeNumber,
}

pub struct KnowledgeCallSpec {
    pub name: &'static str,
    pub args: &'static [(&'static str, KnowledgeArgKind)],
    /// Whether the call is an oracle: its result is uncertain and needs
    /// confidence dispatch. `false` for a write-like effect such as
    /// `knowledge.supersede`, which returns exact data.
    pub oracle: bool,
}

/// The four knowledge capability calls and their required named arguments.
pub const KNOWLEDGE_CALLS: &[KnowledgeCallSpec] = &[
    KnowledgeCallSpec {
        name: "knowledge.query",
        args: &[
            ("query", KnowledgeArgKind::Text),
            ("max_tokens", KnowledgeArgKind::WholeNumber),
        ],
        oracle: true,
    },
    KnowledgeCallSpec {
        name: "knowledge.list",
        args: &[
            ("query", KnowledgeArgKind::Text),
            ("limit", KnowledgeArgKind::WholeNumber),
        ],
        oracle: true,
    },
    KnowledgeCallSpec {
        name: "knowledge.open",
        args: &[
            ("id", KnowledgeArgKind::Text),
            ("max_tokens", KnowledgeArgKind::WholeNumber),
        ],
        oracle: true,
    },
    KnowledgeCallSpec {
        name: "knowledge.supersede",
        args: &[
            ("id", KnowledgeArgKind::Text),
            ("content", KnowledgeArgKind::Text),
        ],
        oracle: false,
    },
];

/// One malformed knowledge call argument, with the span to report.
pub struct KnowledgeArgError {
    pub message: String,
    pub span: Span,
}

impl Expr {
    /// Spec and arguments of a `knowledge.query(...)`, `knowledge.list(...)`,
    /// `knowledge.open(...)` or `knowledge.supersede(...)` capability call,
    /// if this is one.
    ///
    /// The grammar keeps `knowledge` as an ordinary identifier, so the call
    /// parses as a method call on that contextual namespace; no grammar rule
    /// is added. A variable, parameter or field named `knowledge` is
    /// unaffected unless it is called with one of those methods.
    pub fn knowledge_call(&self) -> Option<(&'static KnowledgeCallSpec, &[Spanned<CallArg>])> {
        let Expr::MethodCall(receiver, method, args) = self else {
            return None;
        };
        let Expr::Ident(ns) = &receiver.node else {
            return None;
        };
        if ns != "knowledge" {
            return None;
        }
        KNOWLEDGE_CALLS
            .iter()
            .find(|spec| spec.name.strip_prefix("knowledge.") == Some(method.node.as_str()))
            .map(|spec| (spec, args.as_slice()))
    }
}

/// Validate the named arguments of a knowledge call. Every argument in the
/// call's spec is required and must appear exactly once, with its label.
/// Shared by the checker and the runtime so both reject the same shapes.
pub fn parse_knowledge_call_args<'a>(
    spec: &'static KnowledgeCallSpec,
    args: &'a [Spanned<CallArg>],
    call_span: Span,
) -> Result<Vec<&'a Spanned<CallArg>>, Vec<KnowledgeArgError>> {
    let mut found: Vec<Option<&Spanned<CallArg>>> = vec![None; spec.args.len()];
    let mut errors = Vec::new();

    for arg in args {
        let Some(label) = &arg.node.label else {
            let expected = spec
                .args
                .iter()
                .map(|(name, _)| format!("`{name}:`"))
                .collect::<Vec<_>>()
                .join(" or ");
            errors.push(KnowledgeArgError {
                message: format!("{}: argument must be named ({expected})", spec.name),
                span: arg.span,
            });
            continue;
        };
        let Some(pos) = spec
            .args
            .iter()
            .position(|(name, _)| *name == label.node.as_str())
        else {
            let expected = spec
                .args
                .iter()
                .map(|(name, _)| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(" and ");
            errors.push(KnowledgeArgError {
                message: format!(
                    "{}: unknown argument `{}` (expected {expected})",
                    spec.name, label.node
                ),
                span: label.span,
            });
            continue;
        };
        if found[pos].is_some() {
            errors.push(KnowledgeArgError {
                message: format!("{}: duplicate argument `{}`", spec.name, label.node),
                span: label.span,
            });
        } else {
            found[pos] = Some(arg);
        }
    }

    for (idx, (name, _)) in spec.args.iter().enumerate() {
        if found[idx].is_none() {
            errors.push(KnowledgeArgError {
                message: format!("{}: missing required argument `{name}`", spec.name),
                span: call_span,
            });
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(found
        .into_iter()
        .map(|arg| arg.expect("validated argument present"))
        .collect())
}

#[derive(Debug, Clone)]
pub struct ConstructorExpr {
    pub type_name: Spanned<TypeName>,
    pub args: Vec<Spanned<CallArg>>,
}

#[derive(Debug, Clone)]
pub struct ClassifyExpr {
    pub input: Box<Spanned<Expr>>,
    pub labels: Vec<Spanned<String>>,
    /// Optional routing phase (#361). When set, the executor consults the
    /// configured `[llm.routing]` table to dispatch to a specific provider
    /// chain instead of the runtime default.
    pub phase: Option<Spanned<String>>,
}

#[derive(Debug, Clone)]
pub struct ReasonExpr {
    pub prompt: Box<Spanned<Expr>>,
    /// Optional routing phase (#361). See `ClassifyExpr::phase`.
    pub phase: Option<Spanned<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
}

// ── Statements ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum Stmt {
    /// `name = expr`
    Bind(Spanned<String>, Spanned<Expr>),
    /// `give expr` with optional `with key: value` metadata
    Give(Spanned<Expr>, Vec<Spanned<GiveMeta>>),
    /// `say expr`
    Say(Spanned<Expr>),
    /// `when`/`else` block (confidence-only branching)
    When(Box<WhenBlock>),
    /// `escalate to target`
    Escalate(Spanned<String>),
    /// `memory.field = expr` or `memory.field[idx] = expr`
    MemoryUpdate(Spanned<String>, Option<Spanned<Expr>>, Spanned<Expr>),
    /// Bare expression as statement
    ExprStmt(Spanned<Expr>),
    /// `emit EventName(args)`
    Emit(Spanned<String>, Vec<Spanned<CallArg>>),
    /// `transition to state_name`
    TransitionTo(Spanned<String>),
    /// `start timer_name [for context]`
    StartTimer {
        name: Spanned<String>,
        context: Option<Spanned<Expr>>,
    },
    /// `cancel timer_name [for context]`
    CancelTimer {
        name: Spanned<String>,
        context: Option<Spanned<Expr>>,
    },
    /// `reset timer_name`
    ResetTimer(Spanned<String>),
    /// `forward expr to expr`
    Forward(Spanned<Expr>, Spanned<Expr>),
    /// `learn "fact"` / `learn from interaction(...)` / `learn from document(...)`
    /// Optional second field: `category: "name"` expression.
    Learn(Spanned<LearnSource>, Option<Spanned<Expr>>),
    /// `match expr` with pattern arms
    Match(Box<MatchBlock>),
    /// `if`/`else if`/`else` block
    IfElse(Box<IfElseBlock>),
    /// `for binding in iterable`
    For(Box<ForLoop>),
    /// `[binding =] spawn template [as "alias"]` with optional knowledge/memory transfer
    Spawn(Box<SpawnStmt>),
    /// `retire ["alias"]` with optional knowledge export
    Retire(Box<RetireStmt>),
}

#[derive(Debug, Clone)]
pub struct WhenBlock {
    pub clauses: Vec<Spanned<WhenClause>>,
    pub else_body: Option<Spanned<ElseClause>>,
}

#[derive(Debug, Clone)]
pub struct WhenClause {
    pub predicate: Spanned<ConfidencePred>,
    pub body: Spanned<Stmt>,
}

#[derive(Debug, Clone)]
pub struct ElseClause {
    pub body: Spanned<Stmt>,
}

// ── Match (structural pattern matching) ───────────────────────

#[derive(Debug, Clone)]
pub struct MatchBlock {
    pub subject: Spanned<Expr>,
    pub arms: Vec<Spanned<MatchArm>>,
}

#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Spanned<Pattern>,
    pub body: Spanned<Stmt>,
}

#[derive(Debug, Clone)]
pub enum Pattern {
    Wildcard,
    Binding(String),
    Constructor(String, Vec<Spanned<Pattern>>),
}

// ── If/Else ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct IfElseBlock {
    pub condition: Spanned<Expr>,
    pub then_body: Vec<Spanned<Stmt>>,
    pub else_ifs: Vec<(Spanned<Expr>, Vec<Spanned<Stmt>>)>,
    pub else_body: Option<Vec<Spanned<Stmt>>>,
}

// ── For loop ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ForLoop {
    pub binding: Spanned<String>,
    pub iterable: Spanned<Expr>,
    pub body: Vec<Spanned<Stmt>>,
}

// ── Spawn (runtime agent creation, issue #83) ───────────────

/// `spawn agent_name as "alias"` with optional knowledge/memory transfer options.
#[derive(Debug, Clone)]
pub struct SpawnStmt {
    /// Optional variable binding for the spawned instance UUID.
    pub binding: Option<Spanned<String>>,
    /// Name of the agent declaration to use as template.
    pub template: Spanned<String>,
    /// Optional alias for the spawned instance (template string).
    pub alias: Option<Spanned<Expr>>,
    /// Spawn options: knowledge filter, confidence cap, memory init.
    pub options: Vec<Spanned<SpawnOption>>,
}

/// Options for the spawn statement.
#[derive(Debug, Clone)]
pub enum SpawnOption {
    /// `with knowledge where category == <expr>` — any Text expression,
    /// evaluated at spawn time (#538).
    KnowledgeFilter(Spanned<Expr>),
    /// `with confidence_cap: 0.8`
    ConfidenceCap(Spanned<Expr>),
    /// `with memory field: value`
    MemoryInit(Spanned<String>, Spanned<Expr>),
    /// `isolate worktree "branch"`
    Isolate(IsolateConfig),
}

// ── Sandbox isolation (issue #194) ────────────────────────────

/// Isolation strategy for sandbox creation.
#[derive(Debug, Clone)]
pub enum IsolateStrategy {
    Worktree,
}

/// Configuration for sandbox isolation on spawn or session.
#[derive(Debug, Clone)]
pub struct IsolateConfig {
    pub strategy: Spanned<IsolateStrategy>,
    pub branch: Box<Spanned<Expr>>,
}

// ── Find expression (runtime instance discovery, issue #84) ─

/// `find "alias"` or `find all template [where lifecycle == state]`
#[derive(Debug, Clone)]
pub struct FindExpr {
    pub kind: FindKind,
}

/// The kind of find query.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum FindKind {
    /// `find "alias"` — single lookup by alias
    ByAlias(Spanned<Expr>),
    /// `find all template` — all instances of a template
    AllByTemplate(Spanned<String>),
    /// `find all template where lifecycle == state`
    AllByTemplateFiltered(Spanned<String>, Spanned<String>),
}

// ── Retire (graceful agent termination, issue #86) ──────────

/// `retire ["alias"]` with optional knowledge export.
#[derive(Debug, Clone)]
pub struct RetireStmt {
    /// Optional target alias — `None` means retire self.
    pub target: Option<Spanned<Expr>>,
    /// Optional knowledge export file path.
    pub knowledge_export: Option<Spanned<Expr>>,
}

// ── Give metadata ────────────────────────────────────────────

/// Key-value metadata in `give expr with key: value, ...`
#[derive(Debug, Clone)]
pub struct GiveMeta {
    pub key: Spanned<String>,
    pub value: Spanned<Expr>,
}

// ── Confidence predicates ─────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ConfidencePred {
    pub subject: Spanned<String>,
    pub level: Spanned<ConfLevel>,
}

#[derive(Debug, Clone)]
pub enum ConfLevel {
    /// `.sure` or `.sure(above: 0.9)`
    Sure(Option<f64>),
    /// `.unsure`
    Unsure,
    /// `.unreliable`
    Unreliable,
    /// `.conflicted`
    Conflicted,
}
