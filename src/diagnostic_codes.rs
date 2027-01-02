//! Stable diagnostic codes (#474).
//!
//! Every `Diagnostic` carries a code from [`CODES`]. Codes are stable: they are
//! part of the CLI contract (`forge explain <code>`, conformance `error_code`)
//! and must never be renumbered or reused. Ranges are reserved per checker:
//!
//! | Range       | Source                |
//! |-------------|-----------------------|
//! | E001–E009   | parser                |
//! | E010–E019   | resolver              |
//! | E020–E029   | uncertain checker     |
//! | E030–E039   | pure checker          |
//! | E040–E049   | states checker        |
//! | E050–E069   | boundary checker      |
//! | E070–E079   | requires checker      |
//! | E080–E089   | spawn checker         |
//! | E090–E099   | warden checker        |
//! | E100–E109   | allows checker        |
//! | E110–E129   | schedule checker      |
//! | E130–E139   | correlate checker     |
//! | E140–E149   | webhook checker       |
//! | E150–E159   | command gate checker  |
//! | E160–E164   | resolution checker    |
//! | E165–E167   | emit checker          |
//! | E168        | resolution checker    |
//! | E169        | emit checker          |
//! | E170        | duplicate checker     |
//! | E171        | resolution checker    |
//! | E172        | build                 |
//! | E173        | resolution checker    |
//! | E174        | resolution checker    |
//! | E175        | resolution checker    |
//! | E176        | resolution checker    |
//!
//! Warnings use the same range prefixed with `W` instead of `E`.

pub struct CodeInfo {
    pub code: &'static str,
    pub title: &'static str,
    pub explain: &'static str,
}

pub const CODES: &[CodeInfo] = &[
    CodeInfo {
        code: "E001",
        title: "parse error",
        explain: r#"The parser could not build a syntax tree for this file. The message names the token the grammar expected at the reported position.

Wrong:
pure broken
  do
    give 1 +

Right:
pure fixed
  do
    give 1 + 2"#,
    },
    CodeInfo {
        code: "E002",
        title: "internal parser error",
        explain: r#"The parser failed internally while building the AST. This is a FORGE bug, not a problem with the program; please report the source that triggered it.

Wrong:
task broken
  needs x: Text

Right:
task fixed
  needs x: Text
  gives Text
  do
    give x"#,
    },
    CodeInfo {
        code: "E010",
        title: "unknown capability",
        explain: r#"A capability name is not in the capability registry. Builtins are `llm.*`, `web.*`, `file.*` and `data.*`; skill capabilities must be declared with `use` or by a project manifest.

Wrong:
agent a
  on start(msg: Text)
    give llm.think msg

Right:
use
  llm.reason

agent a
  on start(msg: Text)
    give reason msg"#,
    },
    CodeInfo {
        code: "E011",
        title: "composition type mismatch",
        explain: r#"Two chained capabilities disagree on types: the output of the left side is not accepted by the right side.

Wrong:
task bad
  needs n: Number
  gives Text
  do
    give reason "score {n}" -> classify n

Right:
task good
  needs n: Number
  gives Text
  do
    give reason "score {n}" -> classify "is this good?""#,
    },
    CodeInfo {
        code: "E012",
        title: "capability argument count mismatch",
        explain: r#"A capability is called with the wrong number of arguments; the message states the declared arity.

Wrong:
use
  llm.reason

agent a
  on start(msg: Text)
    give reason msg "and more"

Right:
use
  llm.reason

agent a
  on start(msg: Text)
    give reason msg"#,
    },
    CodeInfo {
        code: "E013",
        title: "capability argument type mismatch",
        explain: r#"An argument's type does not match the declared parameter type of the capability.

Wrong:
agent a
  on start(count: Number)
    give reason count

Right:
agent a
  on start(count: Number)
    give reason "count is {count}""#,
    },
    CodeInfo {
        code: "E014",
        title: "invalid knowledge argument",
        explain: r#"Knowledge calls take named arguments, all required exactly once: `knowledge.query` takes `query: Text` and `max_tokens: Number`; `knowledge.list` takes `query: Text` and `limit: Number`; `knowledge.open` takes `id: Text` and `max_tokens: Number`; `knowledge.supersede` takes `id: Text` and `content: Text`. Number arguments must be non-negative whole numbers.

Wrong:
task bad
  gives Text
  do
    r = knowledge.query(query: "x")
    when r.sure -> give r
    else -> give ""

Right:
task ok
  gives Text
  do
    r = knowledge.query(query: "x", max_tokens: 512)
    when r.sure -> give r
    else -> give """#,
    },
    CodeInfo {
        code: "E020",
        title: "unhandled uncertain value",
        explain: r#"A value produced by an oracle (`recall`, `reason`, `classify`, ...) may be uncertain and must be dispatched with `when` or `match` before it is used. The rule is the same in every body: task `do` and `if fails`, flow stages, agent handlers and `if stuck`, endpoints, and `fn main`.

Wrong:
#! boundary: server

endpoint ask(q: Text) -> Text
  answer = reason "answer {q}"
  give answer

Right:
#! boundary: server

endpoint ask(q: Text) -> Text
  answer = reason "answer {q}"
  when answer.sure -> give answer
  else -> give "unknown""#,
    },
    CodeInfo {
        code: "E021",
        title: "inline oracle result given without dispatch",
        explain: r#"An oracle call is handed straight to `give`/`say` without a confidence dispatch, so the uncertain value would escape the agent unconverted.

Wrong:
task bad
  needs q: Text
  gives Text
  do
    give reason "answer {q}"

Right:
task good
  needs q: Text
  gives Text
  do
    answer = reason "answer {q}"
    when answer.sure -> give answer
    else -> give "unknown""#,
    },
    CodeInfo {
        code: "W020",
        title: "when chain without else matches nothing when confidence is unknown",
        explain: r#"A `when` chain covering `sure`, `unsure` and `unreliable` on a model answer has no `else`. When the provider returns no token probabilities the confidence is unknown, none of the three clauses matches, and nothing runs. Add an `else` for that case.

Wrong:
task bad
  needs q: Text
  gives Text
  do
    answer = reason "answer {q}"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"

Right:
task good
  needs q: Text
  gives Text
  do
    answer = reason "answer {q}"
    when answer.sure -> give answer
    when answer.unsure -> give "unclear"
    when answer.unreliable -> give "unreliable"
    else -> give "unknown""#,
    },
    CodeInfo {
        code: "E030",
        title: "pure function uses a stochastic or side-effecting operation",
        explain: r#"A `pure` function performs an operation that is not deterministic (`reason`, `classify`, `search`, `recall`, `learn`, `spawn`, `find`, ...). Pure functions must stay deterministic.

Wrong:
pure bad
  needs x: Text
  gives Text
  do
    give reason "think about {x}"

Right:
task good
  needs x: Text
  gives Text
  do
    give reason "think about {x}""#,
    },
    CodeInfo {
        code: "E031",
        title: "pure function uses try...or",
        explain: r#"`try...or` wraps a stochastic operation, so it cannot appear in a deterministic `pure` function.

Wrong:
pure bad
  needs x: Text
  gives Text
  do
    give try helper(x) or "fallback"

Right:
task good
  needs x: Text
  gives Text
  do
    give try helper(x) or "fallback""#,
    },
    CodeInfo {
        code: "E032",
        title: "pure function escalates",
        explain: r#"`escalate` is a side effect and cannot appear in a deterministic `pure` function.

Wrong:
pure bad
  needs x: Text
  gives Text
  do
    escalate to human

Right:
task good
  needs x: Text
  gives Text
  do
    escalate to human"#,
    },
    CodeInfo {
        code: "E033",
        title: "pure function calls a non-pure declaration",
        explain: r#"A `pure` function may only call other `pure` functions. A `task`, `flow` or `pool` may be stochastic, side-effecting, or able to reach an LLM or an agent, so calling one from `pure` is refused. The diagnostic names the declaration kind.

Wrong:
pure bad
  needs x: Text
  gives Text
  do
    give enrich(x)

Right:
pure good
  needs x: Text
  gives Text
  do
    give normalize(x)"#,
    },
    CodeInfo {
        code: "E034",
        title: "pure function uses an impure statement or capability",
        explain: r#"A `pure` function may only bind, `give`, `say`, branch (`if`, `when`, `match`) and loop (`for`), and may only call pure functions and built-in capabilities that compute their result from their arguments. Side-effecting statements such as `emit`, `forward`, memory updates, `transition`, timer statements and `retire` are not allowed. Every registered built-in capability except `text.to_number`, `text.replace`, `toml.parse` and `json.parse` is not pure and is refused with the capability name.

Wrong:
pure bad
  needs x: Text
  gives Text
  do
    give web.fetch(x)

Right:
pure good
  needs x: Text
  gives Text
  do
    give text.replace(x, "a", "b")"#,
    },
    CodeInfo {
        code: "E040",
        title: "unknown lifecycle",
        explain: r#"An agent names a `lifecycle:` that is not a declared `states` block.

Wrong:
agent broken
  lifecycle: BogusStates
  on start
    say "hi"

Right:
states Phase
  idle -> active

agent fixed
  lifecycle: Phase
  on start
    say "hi""#,
    },
    CodeInfo {
        code: "E041",
        title: "conflicting lifecycle guards",
        explain: r#"A handler carries more than one `requires lifecycle == ...` guard, so the current state is ambiguous.

Wrong:
agent a
  on tick
    requires lifecycle == idle
    requires lifecycle == active

Right:
agent a
  on tick
    requires lifecycle == idle"#,
    },
    CodeInfo {
        code: "E042",
        title: "unknown state in lifecycle guard",
        explain: r#"A `requires lifecycle == X` guard names a state that the `states` block does not declare.

Wrong:
states Phase
  idle -> active

agent a
  on tick
    requires lifecycle == running

Right:
states Phase
  idle -> active

agent a
  on tick
    requires lifecycle == idle"#,
    },
    CodeInfo {
        code: "E043",
        title: "unknown state in transition",
        explain: r#"A `transition to X` target is not a state declared by the agent's `states` block.

Wrong:
states Phase
  idle -> active

agent broken
  lifecycle: Phase
  on start
    transition to nonexistent

Right:
states Phase
  idle -> active

agent fixed
  lifecycle: Phase
  on start
    requires lifecycle == idle
    transition to active"#,
    },
    CodeInfo {
        code: "E044",
        title: "unguarded transition",
        explain: r#"A transition has no `requires lifecycle == ...` guard, so it can fire from any state.

Wrong:
agent a
  lifecycle: Phase
  on start
    transition to active

Right:
agent a
  lifecycle: Phase
  on start
    requires lifecycle == idle
    transition to active"#,
    },
    CodeInfo {
        code: "E045",
        title: "illegal transition",
        explain: r#"The guarded transition is not an edge declared in the `states` block.

Wrong:
states GamePhase
  waiting -> playing
  playing -> done

agent broken
  lifecycle: GamePhase
  on start
    requires lifecycle == done
    transition to playing

Right:
states GamePhase
  waiting -> playing
  playing -> done

agent fixed
  lifecycle: GamePhase
  on start
    requires lifecycle == waiting
    transition to playing"#,
    },
    CodeInfo {
        code: "E046",
        title: "name not allowed in a transition condition",
        explain: r#"A transition condition sees `memory` only: no handler parameters, locals, `lifecycle` or state names. A bare name is an error, and `memory` appears only as `memory.<field>` (not `memory` alone, `memory["x"]` or `(memory).x`). A capitalized name is an error unless it is a variant declared by the program.

Wrong:
states Phase
  idle -> busy when ready
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy

Right:
states Phase
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy"#,
    },
    CodeInfo {
        code: "E047",
        title: "memory field not declared by a bound agent",
        explain: r#"A transition condition reads `memory.<field>` that an agent bound to the `states` block does not declare. Every bound agent is checked and named.

Wrong:
states Phase
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    score: Number
  on go
    requires lifecycle == idle
    transition to busy

Right:
states Phase
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    score: Number
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy"#,
    },
    CodeInfo {
        code: "E048",
        title: "operation not allowed in a transition condition",
        explain: r#"A transition condition is evaluated deterministically before the state changes: it cannot call a model, perform an effect, use `try...or`, or use `skill` or a pool.

Wrong:
states Phase
  idle -> busy when reason "go"
  busy -> idle

agent worker
  lifecycle: Phase
  on go
    requires lifecycle == idle
    transition to busy

Right:
states Phase
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Phase
  memory
    ready: Bool
  on go
    requires lifecycle == idle
    transition to busy"#,
    },
    CodeInfo {
        code: "W040",
        title: "lifecycle guard too complex for static analysis",
        explain: r#"The lifecycle guard is not a simple state comparison, so the checker cannot verify transitions statically.

Wrong:
agent a
  on tick
    requires lifecycle == pick(state)

Right:
agent a
  on tick
    requires lifecycle == idle"#,
    },
    CodeInfo {
        code: "W041",
        title: "terminal state",
        explain: r#"A state has no outgoing transitions: once entered, the lifecycle cannot leave it.

Wrong:
states Phase
  idle -> done

Right:
states Phase
  idle -> done
  done -> idle"#,
    },
    CodeInfo {
        code: "W042",
        title: "unreachable state",
        explain: r#"A state has no incoming transition and is not an initial state, so nothing can ever enter it.

Wrong:
states Phase
  idle -> done
  orphan -> idle

Right:
states Phase
  idle -> done
  done -> idle"#,
    },
    CodeInfo {
        code: "E050",
        title: "endpoint outside the server boundary",
        explain: r#"`endpoint` declarations are only legal in files whose boundary is `server`.

Wrong:
#! boundary: shared

endpoint login(user: Text) -> Text
  give "ok"

Right:
#! boundary: server

endpoint login(user: Text) -> Text
  give "ok""#,
    },
    CodeInfo {
        code: "E051",
        title: "non-serializable field in a shared type",
        explain: r#"A `shared` type carries a field typed as an agent, pool or flow reference, which cannot cross the wire.

Wrong:
#! boundary: shared

agent Worker
  on start
    say "hi"

type Job
  worker: Worker

Right:
#! boundary: shared

type Job
  worker: Text"#,
    },
    CodeInfo {
        code: "E052",
        title: "emit in a client boundary",
        explain: r#"The event bus is a server-runtime construct, so a one-shot client has no bus to emit onto.

Wrong:
#! boundary: client

agent a
  on start
    emit Ping

Right:
#! boundary: server

agent a
  on start
    emit Ping"#,
    },
    CodeInfo {
        code: "E053",
        title: "spawn in a client boundary",
        explain: r#"`spawn` needs a supervising runtime that outlives a single request; a client is a one-shot process.

Wrong:
#! boundary: client

agent a
  on start
    spawn Worker

Right:
#! boundary: server

agent a
  on start
    spawn Worker"#,
    },
    CodeInfo {
        code: "E054",
        title: "search outside the server boundary",
        explain: r#"`search` makes network requests and can only be used in server boundary files.

Wrong:
#! boundary: client

agent a
  on start
    search "latest news"

Right:
#! boundary: server

agent a
  on start
    search "latest news""#,
    },
    CodeInfo {
        code: "E055",
        title: "web call in a shared boundary",
        explain: r#"`shared` boundary files hold types and pure code; `web.fetch`/`web.post` must live in a server or client file.

Wrong:
#! boundary: shared

fn fetch_it
  give web.fetch("https://example.com")

Right:
#! boundary: server

fn fetch_it
  give web.fetch("https://example.com")"#,
    },
    CodeInfo {
        code: "E056",
        title: "data access in a client boundary",
        explain: r#"Durable storage is a server capability; a client has no storage runtime.

Wrong:
#! boundary: client

fn main
  data.store("key", "value")

Right:
#! boundary: server

fn main
  data.store("key", "value")"#,
    },
    CodeInfo {
        code: "E057",
        title: "file I/O outside the server boundary",
        explain: r#"`file.read`/`file.write` touch the host filesystem and must live in server boundary files.

Wrong:
#! boundary: client

fn main
  say file.read("notes.txt")

Right:
#! boundary: server

fn main
  say file.read("notes.txt")"#,
    },
    CodeInfo {
        code: "E058",
        title: "client code references a server-only symbol",
        explain: r#"A symbol declared in a `server` boundary file is not visible from client code.

Wrong:
#! boundary: client

fn main
  result = server_only_task("hello")

Right:
#! boundary: server

fn main
  result = server_only_task("hello")"#,
    },
    CodeInfo {
        code: "E059",
        title: "server code references a client-only symbol",
        explain: r#"A symbol declared in a `client` boundary file is not visible from server code.

Wrong:
#! boundary: server

fn main
  say client_helper()

Right:
#! boundary: client

fn main
  say client_helper()"#,
    },
    CodeInfo {
        code: "E060",
        title: "shared code references a server-only symbol",
        explain: r#"A symbol declared in a `server` boundary file is not visible from shared code.

Wrong:
#! boundary: shared

fn helper
  say server_only_fn()

Right:
#! boundary: server

fn helper
  say server_only_fn()"#,
    },
    CodeInfo {
        code: "E061",
        title: "shared code references a client-only symbol",
        explain: r#"A symbol declared in a `client` boundary file is not visible from shared code.

Wrong:
#! boundary: shared

fn helper
  say client_only_fn()

Right:
#! boundary: client

fn helper
  say client_only_fn()"#,
    },
    CodeInfo {
        code: "W070",
        title: "requires clause uses the LLM operation `reason`",
        explain: r#"LLM operations are stochastic; preconditions should be deterministic so the guard is reproducible.

Wrong:
agent a
  on verify(msg: Text)
    requires reason "is {msg} valid?"

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W071",
        title: "requires clause uses the LLM operation `classify`",
        explain: r#"`classify` is stochastic; use a `pure` function for preconditions.

Wrong:
agent a
  on verify(msg: Text)
    requires classify msg

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W072",
        title: "requires clause uses the LLM operation `search`",
        explain: r#"`search` is stochastic and network-bound; use a `pure` function for preconditions.

Wrong:
agent a
  on verify(msg: Text)
    requires search "policy for {msg}"

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W073",
        title: "requires clause uses a knowledge operation (`recall` or `knowledge.*`)",
        explain: r#"Knowledge retrieval (`recall`, `knowledge.query`, `knowledge.list`, or `knowledge.open`) is non-deterministic, and `knowledge.supersede` is a knowledge write effect; preconditions should be deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires recall "{msg}"

Wrong:
agent a
  on verify(msg: Text)
    requires knowledge.query(query: "{msg}", max_tokens: 100)

Wrong:
agent a
  on verify(msg: Text)
    requires knowledge.list(query: "{msg}", limit: 5) == ""

Wrong:
agent a
  on verify(msg: Text)
    requires knowledge.supersede(id: "x", content: msg) == ""

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W074",
        title: "requires clause uses try...or",
        explain: r#"`try...or` wraps a stochastic operation, which makes the precondition non-deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires try classify(msg) or false

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W075",
        title: "requires clause calls a task",
        explain: r#"Tasks may be stochastic or side-effecting; preconditions should call `pure` functions only.

Wrong:
agent a
  on verify(msg: Text)
    requires helper(msg)

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W076",
        title: "requires clause uses `find`",
        explain: r#"`find` reads live runtime state, which is not deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires find "room_42" != none

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W077",
        title: "requires clause uses `exec`",
        explain: r#"`exec` runs an external process; its result is not deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires exec("date") != ""

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W078",
        title: "requires clause uses command/session",
        explain: r#"`command` and `session` run external processes; their results are not deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires command("ls") != ""

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W079",
        title: "requires clause uses `session`",
        explain: r#"A `session` delegates to an external agent, which is not deterministic.

Wrong:
agent a
  on verify(msg: Text)
    requires session("reviewer") != ""

Right:
agent a
  on verify(msg: Text)
    requires is_valid(msg)"#,
    },
    CodeInfo {
        code: "W080",
        title: "spawned agent has no failure policy",
        explain: r#"An agent with no `if stuck ...` handler cannot recover its spawned specialists; Principle VII asks for accountability when a spawn goes wrong.

Wrong:
agent worker
  on start
    say "hi"

agent boss
  on start
    spawn worker

Right:
agent worker
  on start
    say "hi"
  if stuck for 3 turns
    restart

agent boss
  on start
    spawn worker"#,
    },
    CodeInfo {
        code: "W081",
        title: "find references an unknown agent template",
        explain: r#"`find` targets an agent template that is not declared in the program, so the lookup can never match.

Wrong:
agent boss
  on start
    found = find all "ghost"
    say "done"

Right:
agent ghost
  on start
    say "hi"

agent boss
  on start
    found = find all "ghost"
    say "done""#,
    },
    CodeInfo {
        code: "E090",
        title: "warden manages an undeclared symbol",
        explain: r#"A warden's `manages` list names an agent or warden that is not declared in the file.

Wrong:
agent bot
  on start
    say "hi"

warden supervisor
  manages [ghost]

Right:
agent bot
  on start
    say "hi"

warden supervisor
  manages [bot]"#,
    },
    CodeInfo {
        code: "E091",
        title: "warden `after` count does not increase",
        explain: r#"Escalation steps must appear in increasing turn order, so each `after N:` count must be greater than the previous one.

Wrong:
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart
    after 2: escalate

Right:
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart
    after 5: escalate"#,
    },
    CodeInfo {
        code: "E092",
        title: "warden escalation ladder does not increase severity",
        explain: r#"Responses must escalate in severity: nudge < downgrade < restart < replace < escalate.

Wrong:
warden supervisor
  manages [bot]
  on stuck: restart, self
    after 3: nudge

Right:
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart"#,
    },
    CodeInfo {
        code: "E093",
        title: "system binds a supervised agent more than once",
        explain: r#"A warden supervises one instance per name, so a system may bind a managed agent only once; otherwise only one of the instances would be supervised.

Wrong:
warden supervisor
  manages [worker]

agent worker
  on start
    say "working"

system s
  use
    a: worker
    b: worker

Right:
warden supervisor
  manages [worker]

agent worker
  on start
    say "working"

system s
  use
    a: worker"#,
    },
    CodeInfo {
        code: "W090",
        title: "warden does not cover every failure type",
        explain: r#"A warden without policies for all six failure types leaves those failures unsupervised.

Wrong:
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart

Right:
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart
  on crash: restart, self
  on hallucination: nudge, self
  on contradiction: nudge, self
  on budget: nudge, self
  on timeout: restart, self"#,
    },
    CodeInfo {
        code: "W091",
        title: "warden restart or replace has no limit",
        explain: r#"A warden policy, or an agent's `warden_override` policy, that answers a failure with `restart` or `replace` and no way to stop the repetition restarts the agent forever when it always fails. End the repetition with an `after N: escalate` step on that policy, or a `max_retries ... then escalate` cap on the warden. A warden policy that every managed agent overrides for its failure type is not warned; the overrides are checked instead, and `max_retries` covers them too.

Wrong:
agent bot
  on start
    say "hi"

warden supervisor
  manages [bot]
  on stuck: nudge, self
  on crash: restart, self
  on hallucination: nudge, self
  on contradiction: nudge, self
  on budget: nudge, self
  on timeout: nudge, self

Right:
agent bot
  on start
    say "hi"

warden supervisor
  manages [bot]
  on stuck: nudge, self
  on crash: restart, self
    after 2: escalate
  on hallucination: nudge, self
  on contradiction: nudge, self
  on budget: nudge, self
  on timeout: nudge, self"#,
    },
    CodeInfo {
        code: "E100",
        title: "allows pattern does not start with skill.",
        explain: r#"Every allow-list entry must be a `skill.<namespace>` pattern; other namespaces are not gated by `allows`.

Wrong:
agent a
  allows github.*

Right:
agent a
  allows skill.github.*"#,
    },
    CodeInfo {
        code: "E101",
        title: "allows pattern has a malformed wildcard",
        explain: r#"Only a trailing `.*` segment is supported; a `*` anywhere else matches nothing.

Wrong:
agent a
  allows skill.git*ub

Right:
agent a
  allows skill.github.*"#,
    },
    CodeInfo {
        code: "E102",
        title: "skill call outside the agent's allow-list",
        explain: r#"The agent declares `allows` patterns and this skill call is not covered by any of them, so the call is rejected.

Wrong:
agent a
  allows skill.github.*

  on start
    issues = skill.exec.ripgrep("TODO")

Right:
agent a
  allows skill.github.*, skill.exec.ripgrep

  on start
    issues = skill.exec.ripgrep("TODO")"#,
    },
    CodeInfo {
        code: "E110",
        title: "schedule is missing a when: clause",
        explain: r#"Every schedule must declare when it fires: `when: daily at "HH:MM"`, `when: every <duration>` or `when: cron "..."`.

Wrong:
agent a
  schedule hb
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E111",
        title: "schedule is missing a mode: clause",
        explain: r#"Every schedule must declare how it fires: `mode: spawn` (with a `prompt:`) or `mode: wake` (with an `emit:` or a `.tick` handler).

Wrong:
agent a
  schedule hb
    when: every 6h

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E112",
        title: "spawn schedule is missing a prompt:",
        explain: r#"`mode: spawn` starts a stateless turn, so it must say what that turn should do.

Wrong:
agent a
  schedule hb
    when: every 6h
    mode: spawn

Right:
agent a
  schedule hb
    when: every 6h
    mode: spawn
    prompt: "check the queue""#,
    },
    CodeInfo {
        code: "E113",
        title: "wake schedule delivers nothing",
        explain: r#"`mode: wake` must deliver an event: declare `emit:` with a matching `on` handler, or add a `on <schedule>.tick` handler.

Wrong:
agent a
  schedule hb
    when: every 6h
    mode: wake

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat
  on Heartbeat
    say "tick""#,
    },
    CodeInfo {
        code: "E114",
        title: "duplicate schedule name",
        explain: r#"Schedule names must be unique within an agent.

Wrong:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat
  schedule hb
    when: every 1d
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat
  schedule daily
    when: every 1d
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E115",
        title: "duplicate schedule option",
        explain: r#"An option appears twice in the same schedule block; keep one.

Wrong:
agent a
  schedule hb
    when: every 6h
    when: every 1d
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E116",
        title: "invalid cron expression",
        explain: r#"FORGE cron uses standard 5-field Unix syntax: `m h dom mon dow` (for example `0 9 * * *` for 09:00 daily).

Wrong:
agent a
  schedule hb
    when: cron "every morning"
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: cron "0 9 * * *"
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E117",
        title: "invalid time literal",
        explain: r#"Time literals are 24-hour `"HH:MM"`: hour 0-23 and minute 0-59.

Wrong:
agent a
  schedule hb
    when: daily at "25:00"
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: daily at "09:00"
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E118",
        title: "zero schedule duration",
        explain: r#"An `every` interval must be positive, otherwise the schedule can never fire.

Wrong:
agent a
  schedule hb
    when: every 0s
    mode: wake
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: every 30s
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E119",
        title: "schedule name collides with a timer or event name",
        explain: r#"Names must be unique across timers, schedules and handler events within an agent.

Wrong:
agent a
  timer hb: 300s
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat

Right:
agent a
  timer hb: 300s
  schedule heartbeat
    when: every 6h
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "W110",
        title: "spawn schedule has an extraneous emit:",
        explain: r#"`emit:` is ignored under `mode: spawn`; remove it or switch to `mode: wake`.

Wrong:
agent a
  schedule hb
    when: every 6h
    mode: spawn
    prompt: "check the queue"
    emit: Heartbeat

Right:
agent a
  schedule hb
    when: every 6h
    mode: spawn
    prompt: "check the queue""#,
    },
    CodeInfo {
        code: "W111",
        title: "wake schedule has an extraneous prompt:",
        explain: r#"`prompt:` is ignored under `mode: wake`; remove it or switch to `mode: spawn`.

Wrong:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat
    prompt: "check the queue"

Right:
agent a
  schedule hb
    when: every 6h
    mode: wake
    emit: Heartbeat"#,
    },
    CodeInfo {
        code: "E130",
        title: "correlate references an unknown event",
        explain: r#"The event named in `correlate on Event.field` has no top-level `event` declaration.

Wrong:
agent a
  correlate on SlackMention.thread_ts
    mode: wake

Right:
event SlackMention
  thread_ts: Text

agent a
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E131",
        title: "correlate references an unknown event field",
        explain: r#"The correlation field does not exist on the event declaration.

Wrong:
event SlackMention
  thread_ts: Text

agent a
  correlate on SlackMention.channel
    mode: wake

Right:
event SlackMention
  thread_ts: Text

agent a
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E132",
        title: "correlate field is not Text",
        explain: r#"Correlation keys are compared as strings, so the event field must be `Text`.

Wrong:
event Tick
  seq: Number

agent a
  correlate on Tick.seq
    mode: wake

Right:
event Tick
  seq: Text

agent a
  correlate on Tick.seq
    mode: wake"#,
    },
    CodeInfo {
        code: "E133",
        title: "correlate key is not persisted",
        explain: r#"The specialist must persist the correlation key between sessions: add a matching `Text` field to `memory persistent`.

Wrong:
event SlackMention
  thread_ts: Text

agent a
  correlate on SlackMention.thread_ts
    mode: wake

Right:
event SlackMention
  thread_ts: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E134",
        title: "correlate block is missing mode:",
        explain: r#"Every correlate block must declare how it routes matched events: `mode: wake` or `mode: spawn`.

Wrong:
agent a
  correlate on SlackMention.thread_ts

Right:
agent a
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E135",
        title: "correlate delivers no handled event",
        explain: r#"Every correlate block must deliver an event the agent handles, in both `mode: wake` and `mode: spawn`: either provide `emit: SomeEvent` with an `on SomeEvent` handler in the same agent, or handle the inbound event with `on <inbound event>`.

Wrong:
event SlackMention
  thread_ts: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
  on start
    say "ready"

Right:
event SlackMention
  thread_ts: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
  on SlackMention
    say "matched""#,
    },
    CodeInfo {
        code: "E136",
        title: "duplicate correlate block",
        explain: r#"Only one correlate block per `(event, field)` pair is allowed in an agent.

Wrong:
agent a
  correlate on SlackMention.thread_ts
    mode: wake
  correlate on SlackMention.thread_ts
    mode: spawn

Right:
agent a
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E137",
        title: "duplicate correlate option",
        explain: r#"An option appears twice in the same correlate block; keep one.

Wrong:
agent a
  correlate on SlackMention.thread_ts
    mode: wake
    mode: spawn

Right:
agent a
  correlate on SlackMention.thread_ts
    mode: wake"#,
    },
    CodeInfo {
        code: "E138",
        title: "correlate emits an unknown event",
        explain: r#"The event named in a correlate block's `emit:` has no top-level `event` declaration.

Wrong:
event SlackMention
  thread_ts: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
    emit: SlackReply
  on start
    say "ready"

Right:
event SlackMention
  thread_ts: Text

event SlackReply
  thread_ts: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
    emit: SlackReply
  on SlackReply
    say "matched""#,
    },
    CodeInfo {
        code: "E139",
        title: "correlate emitted event field mismatch",
        explain: r#"A correlated `emit:` event receives the inbound event's fields, so every field it declares must exist on the inbound event with the same type.

Wrong:
event SlackMention
  thread_ts: Text

event SlackReply
  thread_ts: Text
  channel: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
    emit: SlackReply
  on SlackReply
    say "matched"

Right:
event SlackMention
  thread_ts: Text
  channel: Text

event SlackReply
  thread_ts: Text
  channel: Text

agent a
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
    emit: SlackReply
  on SlackReply
    say "matched""#,
    },
    CodeInfo {
        code: "E140",
        title: "webhook block is missing mode:",
        explain: r#"Every webhook must declare how it routes the inbound request: `mode: wake` or `mode: spawn`.

Wrong:
agent a
  webhook approval
    emit: ApprovalResponse

Right:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse"#,
    },
    CodeInfo {
        code: "E141",
        title: "webhook block is missing emit:",
        explain: r#"A webhook must deliver a typed event so the receiver is a declared handler.

Wrong:
agent a
  webhook approval
    mode: wake

Right:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse"#,
    },
    CodeInfo {
        code: "E142",
        title: "webhook emits an unknown event",
        explain: r#"The emitted event has no top-level `event` declaration in scope.

Wrong:
agent a
  webhook approval
    mode: wake
    emit: Ghost

Right:
event ApprovalResponse
  request_id: Text

agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse"#,
    },
    CodeInfo {
        code: "E143",
        title: "wake webhook has no matching handler",
        explain: r#"`mode: wake` rehydrates the session only if the emitted event is handled by the agent.

Wrong:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse

Right:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse
  on ApprovalResponse
    say "approved""#,
    },
    CodeInfo {
        code: "E144",
        title: "duplicate webhook block",
        explain: r#"Only one webhook block per trigger name is allowed in an agent.

Wrong:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse
  webhook approval
    mode: spawn
    emit: ApprovalResponse

Right:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse"#,
    },
    CodeInfo {
        code: "E145",
        title: "duplicate webhook option",
        explain: r#"An option appears twice in the same webhook block; keep one.

Wrong:
agent a
  webhook approval
    mode: wake
    mode: spawn
    emit: ApprovalResponse

Right:
agent a
  webhook approval
    mode: wake
    emit: ApprovalResponse"#,
    },
    CodeInfo {
        code: "E150",
        title: "command result used before checking success",
        explain: r#"A `command`/`exec` result reached a decision (`give`, `emit`, or the prompt of a `reason`/`classify`) before the body checked whether the command succeeded. A failed command must never be reinterpreted as success by an oracle verdict (#431).

Wrong:
task accept_tests
  gives Text
  do
    tests = command ["cargo", "test"] timeout 10m
    verdict = classify "Did the tests pass? {tests.stdout}" into ["pass", "fail"]
    when verdict.sure -> give verdict
    else -> give "unknown"

Right:
task accept_tests
  gives Text
  do
    tests = command ["cargo", "test"] timeout 10m
    if tests.success
      verdict = classify "Did the tests pass? {tests.stdout}" into ["pass", "fail"]
      when verdict.sure -> give verdict
      else -> give "unknown"
    else
      give "tests failed: {tests.stderr}""#,
    },
    CodeInfo {
        code: "E160",
        title: "undeclared call target",
        explain: r#"A plain call names a task, pure, flow or pool that does not exist, so the call can only fail at runtime. `fn main` is the entry point, not a call target.

`forge check` only sees the files it is handed: if the missing name is declared in a sibling source, check the files together with `forge check --merge <files>` or, for a project with a manifest, `forge check --manifest forge.project.toml`.

Wrong:
fn main
  say judge("x")

Right:
pure judge
  needs x: Text
  gives Text
  do
    give x

fn main
  say judge("x")"#,
    },
    CodeInfo {
        code: "E161",
        title: "impossible match pattern",
        explain: r#"A constructor pattern names something the scrutinee can never hold: not a declared or built-in type, and not one of the scrutinee's statically known values (`classify ... into [...]` labels, or the literal `give`s of the producing function). The arm is dead code and silently falls through to `_`.

Wrong:
task t
  needs pick: Text
  gives Text
  do
    result = classify pick into ["Buy"]
    match result
      Nonexistent(who) -> give "never"
      _ -> give "other"

Right:
task t
  needs pick: Text
  gives Text
  do
    result = classify pick into ["Buy"]
    match result
      Buy(who) -> give "buy"
      _ -> give "other""#,
    },
    CodeInfo {
        code: "E162",
        title: "case-mismatched tag pattern",
        explain: r#"Tags compare exact text, so an arm whose name differs only in case from a known value never matches and silently falls through to `_`.

Wrong:
task t
  needs pick: Text
  gives Text
  do
    result = classify pick into ["Positive"]
    match result
      POSITIVE -> give "up"
      _ -> give "other"

Right:
task t
  needs pick: Text
  gives Text
  do
    result = classify pick into ["Positive"]
    match result
      Positive -> give "up"
      _ -> give "other""#,
    },
    CodeInfo {
        code: "E163",
        title: "removed raw interpolation",
        explain: r#"`{!expr}` raw interpolation was removed in v0.3 together with the `Html` type (#485). It exists only to skip the Html auto-escaping, and template strings no longer escape anything. The syntax stays in the grammar so `{!x}` cannot silently parse as the negation `{ !x }`.

Wrong:
fn main
  name = "world"
  say "hello {!name}"

Right:
fn main
  name = "world"
  say "hello {name}""#,
    },
    CodeInfo {
        code: "E164",
        title: "removed type name",
        explain: r#"A declaration names a type the language no longer has. `Html` was removed in v0.3 (#485): endpoints and pure functions return `Text`, and the caller decides how to render it.

Wrong:
#! boundary: server

endpoint page() -> Html
  give "<h1>Hello</h1>"

Right:
#! boundary: server

endpoint page() -> Text
  give "<h1>Hello</h1>""#,
    },
    CodeInfo {
        code: "E165",
        title: "emit outside an agent",
        explain: r#"`emit` publishes to the system event bus, which only exists inside an agent handler or an endpoint. `fn main` has neither, so the statement can only fail at runtime. An `on start` handler starts a chain when the program runs.

Wrong:
fn main
  emit Kickoff(topic: "hello")

Right:
event Kickoff
  topic: Text

agent starter
  on request(topic: Text)
    emit Kickoff(topic: topic)"#,
    },
    CodeInfo {
        code: "E166",
        title: "reserved warden event name",
        explain: r#"`WardenRestarted` and `WardenEscalated` are reserved event names published by the runtime. A program cannot declare or emit them; subscribe to them and handle them with `on`.

Wrong:
event WardenRestarted
  warden_name: Text

Right:
agent supervisor
  subscribe WardenRestarted
  on WardenRestarted(warden_name: Text)
    say warden_name"#,
    },
    CodeInfo {
        code: "E167",
        title: "invalid reserved event handler",
        explain: r#"A handler for a reserved warden event may take only fields from that event's schema, each with its exact type and no repeated name. A subset, in any order, is allowed, and so is no parameter list.

Wrong:
agent supervisor
  subscribe WardenEscalated
  on WardenEscalated(attempt: Text)
    say "escalated"

Right:
agent supervisor
  subscribe WardenEscalated
  on WardenEscalated(attempt: Number, terminal: Bool)
    say "escalated""#,
    },
    CodeInfo {
        code: "E168",
        title: "undeclared name",
        explain: r#"A plain name is read where no parameter, binding, loop variable, pattern binding, built-in or injected scope name can have bound it on any path first, so the read can only fail at runtime with `undefined variable`. The help suggests the closest name in scope or runtime namespace; a name bound on any path in the same body, or in an earlier loop pass, is accepted. A task's `if fails` block starts fresh with the task's parameters only: a name bound in the body is reported here because the body may fail before binding it, while a parameter the body reassigns keeps its original type in the block.

Wrong:
task show
  gives Text
  do
    give nothing

Right:
task show
  gives Text
  do
    nothing = "value"
    give nothing"#,
    },
    CodeInfo {
        code: "E169",
        title: "handler parameter does not match its event",
        explain: r#"A handler for a declared event may take only parameters that name fields of that event, each with the field's type; repeated parameters are reported. A subset, in any order, is allowed, and so are no parameters and a return type. The `event` declaration is the contract: fields that only happen to arrive (webhook body, undeclared `emit` label, extra inbound `correlate` fields, `forge send`) must be declared before a handler can take them, while runtime-added `prompt: Text` for a spawn schedule, `request_id: Text`/`approved: Bool`/`comment: Text` for a declared `ApprovalResponse`, and `argN`/`arg_N` are allowed. A pool or dispatch handler is checked when its name is a declared event; handlers whose event name is not declared (`start`, timer `.expired`, undeclared pool and dispatch names) are not checked. Reserved warden events stay `E167`.

Wrong:
event Ping
  n: Number

agent worker
  subscribe Ping
  on Ping(other: Text)
    say "got {other}"

Right:
event Ping
  n: Number

agent worker
  subscribe Ping
  on Ping(n: Number)
    say "got {n}""#,
    },
    CodeInfo {
        code: "E170",
        title: "duplicate top-level declaration",
        explain: r#"A top-level declaration repeats a name already declared in the same file, or a second `system` or `fn main` appears. The first declaration wins at runtime, so the checker rejects the later one on its name (or on the `fn main` header). The message names the kind and the line of the first declaration. The same rules already apply across files of a composed program.

Wrong:
event Ping
  n: Number
event Ping
  m: Text

Right:
event Ping
  n: Number"#,
    },
    CodeInfo {
        code: "E171",
        title: "give does not match gives",
        explain: r#"A `give` whose type is certain and cannot be the declared type: for example literals, templates, comparisons, arithmetic, array literals, record constructors, `needs` parameters, calls with a declared type, and names certain on every path. Anything else is not reported; there is no run-time check. A task's `if fails` block is checked against `gives` like its body, and its parameters keep the type they were declared with; a name the body binds is `E168` in the block. In a flow only the last stages' `give`s are checked; names used as values (`Draw`), undeclared type names and declarations with a built-in type that has no value of its own are not reported.

Wrong:
pure f
  gives Text
  do
    give 42

Right:
pure f
  gives Text
  do
    give "42""#,
    },
    CodeInfo {
        code: "E172",
        title: "skill in a built program",
        explain: r#"`forge build` packs program sources, not skills. A program that uses a skill cannot be built; run it with `forge run` or `forge serve` instead.

Wrong:
agent worker
  on start
    say skill.demo.run("x")

Right:
fn main
  say "no skill""#,
    },
    CodeInfo {
        code: "E173",
        title: "unknown built-in function or method",
        explain: r#"A call or member of a built-in namespace, or a method or property of a value, that does not exist is E173. Built-in namespaces are `text`, `data`, `knowledge`, `file`, `json`, `toml`, `web`, `proc`, `command`, `session`, `env`, `llm` (language forms `reason` and `classify`) and `skill` (methods resolved from the project manifest). The error names the whole call: `unknown function` for a namespace member such as `text.length`, `unknown method` for a value method such as `t.to_lower()`. The help names the closest member and, when the name exists as a method or property of the value, its correct form: `use` followed by `t.length` or `t.lower()`.

A method or property that no built-in type, record field, event field, pool, agent, skill or memory can have is E173 too. A value of a known type only accepts that type's members; a value whose type is unknown is not rejected when the name exists on some type. A namespace member wins over a local value with the same name: `text.to_number(text, 0)` with a local `text` is the built-in. Only a name the namespace does not have uses the local value: `text.lower()` on a local `text` calls the value method. If neither exists it is E173. `skill` calls are dynamic and are not checked against a fixed member list.

Wrong:
fn main
  t = "Ab"
  say text.length(t)

Right:
fn main
  t = "Ab"
  say t.length"#,
    },
    CodeInfo {
        code: "E174",
        title: "pool call argument count",
        explain: r#"A call to a pool whose worker is an agent passes the event name followed by arguments for one list of names: a declared event's fields in declaration order when the event is declared, also when the handler declares parameters; otherwise the handler's parameters in order. Each argument binds to its name and to `arg_N` (`arg_0`, `arg_1`, ...), so a handler with a subset of a declared event's fields can read the others as with `emit`. The count is checked against the same list, and only if the handler declares parameters: a handler with declared parameters is refused with a wrong count even if it reads only `arg_N`, so such a program has to change its call or drop the parameters. A handler without parameters accepts any number of arguments as `arg_N` bindings. A call with no event name uses the `default` handler. A literal event name may be parenthesized.

Wrong:
agent helper
  on ask(q: Text)
    give "got {q}"

pool helpers
  workers: helper * 2
  strategy: fastest

fn main
  say helpers("ask")

Right:
agent helper
  on ask(q: Text)
    give "got {q}"

pool helpers
  workers: helper * 2
  strategy: fastest

fn main
  say helpers("ask", "hi")"#,
    },
    CodeInfo {
        code: "E175",
        title: "call argument binding error",
        explain: r#"A call to a `task`, `pure` or `flow` binds its arguments to the callee's declared parameters. Positional arguments fill parameters in declaration order, and a labeled argument goes to the parameter with that name. Arguments are evaluated in source order. A label that names no parameter, a parameter given more than once, a positional argument after a labeled one, a missing argument and too many arguments are `E175`. The message names the callee and the parameter. The runtime applies the same rules, so an unchecked program fails with the same error instead of binding by position. Type constructors, pools, skills and built-in functions follow their own rules.

Wrong:
pure minus
  needs a: Number, b: Number
  gives Number
  do
    give a - b

fn main
  say minus(1)

Right:
pure minus
  needs a: Number, b: Number
  gives Number
  do
    give a - b

fn main
  say minus(b: 1, a: 10)"#,
    },
    CodeInfo {
        code: "E176",
        title: "call argument type mismatch",
        explain: r#"A `task`, `pure` or `flow` call argument whose type is certain and cannot be the parameter's declared type is `E176`. The message names the callee, the parameter, the argument type and the declared type. An argument of unknown type is accepted, and the runtime does not check types at call sites. Type constructors, pools, skills and built-in functions follow their own rules.

Wrong:
pure minus
  needs a: Number, b: Number
  gives Number
  do
    give a - b

fn main
  say minus("ten", 1)

Right:
pure minus
  needs a: Number, b: Number
  gives Number
  do
    give a - b

fn main
  say minus(10, 1)"#,
    },
];

/// Look up a diagnostic code. Returns `None` for unknown codes.
pub fn lookup(code: &str) -> Option<&'static CodeInfo> {
    CODES.iter().find(|c| c.code == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for info in CODES {
            assert!(seen.insert(info.code), "duplicate code {}", info.code);
        }
    }

    #[test]
    fn every_code_matches_the_contract_pattern() {
        for info in CODES {
            let bytes = info.code.as_bytes();
            assert_eq!(bytes.len(), 4, "bad code length: {}", info.code);
            assert!(
                bytes[0] == b'E' || bytes[0] == b'W',
                "bad code prefix: {}",
                info.code
            );
            assert!(
                bytes[1..].iter().all(u8::is_ascii_digit),
                "bad code digits: {}",
                info.code
            );
        }
    }

    #[test]
    fn every_explain_has_a_wrong_and_a_right_snippet() {
        for info in CODES {
            assert!(
                info.explain.contains("Wrong:"),
                "{} has no Wrong: snippet",
                info.code
            );
            assert!(
                info.explain.contains("Right:"),
                "{} has no Right: snippet",
                info.code
            );
            assert!(!info.title.is_empty(), "{} has no title", info.code);
        }
    }

    #[test]
    fn lookup_finds_every_registered_code() {
        for info in CODES {
            assert_eq!(lookup(info.code).map(|c| c.code), Some(info.code));
        }
        assert!(lookup("E999").is_none());
    }

    /// Every code passed to a `Diagnostic` constructor in `src/` must be
    /// registered above. Codes are scanned literally: `"E123"` / `"W123"`.
    #[test]
    fn constructor_codes_are_registered() {
        const SOURCES: &[&str] = &[
            include_str!("parser.rs"),
            include_str!("resolver.rs"),
            include_str!("diagnostic.rs"),
            include_str!("checker/allows_checker.rs"),
            include_str!("checker/boundary_checker.rs"),
            include_str!("checker/command_gate_checker.rs"),
            include_str!("checker/correlate_checker.rs"),
            include_str!("checker/duplicate_checker.rs"),
            include_str!("checker/emit_checker.rs"),
            include_str!("checker/pure_checker.rs"),
            include_str!("checker/requires_checker.rs"),
            include_str!("checker/resolution_checker.rs"),
            include_str!("checker/schedule_checker.rs"),
            include_str!("checker/spawn_checker.rs"),
            include_str!("checker/states_checker.rs"),
            include_str!("checker/uncertain_checker.rs"),
            include_str!("checker/warden_checker.rs"),
            include_str!("checker/webhook_checker.rs"),
        ];

        for source in SOURCES {
            for code in literal_codes(source) {
                assert!(
                    lookup(code).is_some(),
                    "code {code} is used by a diagnostic but missing from CODES"
                );
            }
        }
    }

    #[test]
    fn literal_code_scan_finds_codes() {
        assert_eq!(
            literal_codes(r#"Diagnostic::error("E012", f, m, s, l)"#),
            vec!["E012"]
        );
        assert_eq!(
            literal_codes(r#"Diagnostic::warning("W070", ...)"#),
            vec!["W070"]
        );
        assert!(literal_codes(r#""not a code""#).is_empty());
    }

    /// Collect every `"E123"`/`"W123"` literal in a source file.
    fn literal_codes(source: &str) -> Vec<&str> {
        let bytes = source.as_bytes();
        let mut found = Vec::new();
        for i in 0..bytes.len().saturating_sub(5) {
            if bytes[i] == b'"'
                && (bytes[i + 1] == b'E' || bytes[i + 1] == b'W')
                && bytes[i + 2..i + 5].iter().all(u8::is_ascii_digit)
                && bytes[i + 5] == b'"'
            {
                found.push(&source[i + 1..i + 5]);
            }
        }
        found
    }
}
