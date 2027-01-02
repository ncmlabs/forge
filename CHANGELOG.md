# Changelog

All notable changes to FORGE will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed
- Calls to `task`, `pure` and `flow` bind labeled arguments by parameter name
  and are checked against the declared parameters (#921). Arguments evaluate in
  source order and positional arguments fill `needs` parameters in declaration
  order, so `f(b: 1, a: 10)` fills `a` with 10 and `b` with 1 instead of binding
  by position. `forge check` reports binding faults as `E175` and a certain
  argument type mismatch as `E176`; arguments of unknown type stay accepted.
  **Breaking:** a missing, extra or unknown argument, a repeated parameter or a
  positional argument after a labeled one is now rejected; the runtime applies
  the same binding rules to unchecked programs. Pools (`E174`), type
  constructors, skills and built-in calls keep their own argument rules.

## [0.3.0] - 2027-01-02

Agent-Native FORGE: a language an agent can learn from one page and check
through the command line. Four groups of changes can break a v0.2.0 program:
confidence is measured or unknown (#814), `when` lines on the same level in
`fn main` and endpoints are one block (#863), uncertain values must be handled
in more places (#871), and the web stack (`Html`, `html.*`, `markdown.render`,
static files, `serve --watch`) left the core (#485). The entries marked
**Breaking** and the Removed section say what to change.

Still open: the authoring benchmark (#483) has no results for Claude yet, and
the local model has only its first baseline.

### Added
- Checker warning `W091` (#880): a warden policy or an agent's
  `warden_override` policy that answers with `restart` or `replace` and has
  neither an `after N: escalate` step nor a `max_retries` cap on the warden
  warns once per policy at that policy; a warden policy every managed agent
  overrides for its failure type is not warned, `max_retries` covers the
  overrides too, and `forge explain W091` shows both ways to set a limit.
- Blank lines and comment lines between any two lines of a program (#868):
  they mean nothing, a body still ends where the indentation ends, and a
  comment line's indentation does not matter.
- Block statements in `fn main` and endpoints at normal indentation (#863): `when … else`,
  `if … else if … else`, `for` and `match` are indented as in a task. The
  indentation needed before (bodies at 6 spaces, `else` at 4) still works.
- Build diagnostic (`E172`): `forge build` refuses any skill use (`use` entry
  or call) with the program's other diagnostics before `cargo` runs. The error
  names the skill, its location and `forge run` / `forge serve`; a declared
  skill gives `E172` instead of `E010`. Built programs do not contain skills.
- Checker (`E173`, #885): `forge check` now rejects an unknown member of a
  built-in namespace (`text.length(t)`, `knowledge.nonsense("a")`) and an
  unknown method or property of a value (`t.nonsense()`, `t.to_lower()`,
  `t.length()`), naming the whole call and, in the help, the closest member
  and the value form (``use `t.length` ``, ``use `t.lower()` ``). A value of
  a known type only accepts that type's members; a value of unknown type is
  not rejected when the name exists on some type. A local value or parameter named like a namespace does not hide
  an existing namespace member: `needs text: Text` with
  `text.to_number(text, 0)` calls the built-in function. Only a name the
  namespace does not have uses the local value (`text.lower()` on a local
  `text`); if neither exists it is `E173`. Runtime errors name the whole call
  too (`unknown function` / `unknown method` plus the call); checker and
  runtime read one table (`src/builtins.rs`), guarded by a comparison test.
  `E172` still refuses skill uses in `forge build`. The reference and
  `docs/forge-card.md` list the namespaces, members, methods and properties.
- Trace event `StateTransition` (#838): each `transition to` of an agent writes
  its old and new state and whether it was `changed` or `refused`, with the
  reason. It contains no memory content.
- Checker (`E171`): `forge check` now rejects a `give` whose type is
  certain and cannot be the declared type — literals, templates,
  comparisons, arithmetic, array literals, record constructors, `needs`
  parameters, calls with a declared type, and names certain on every path.
  Anything else gives no diagnostic, and there is no run-time check. In a
  flow only the last stages' `give`s are checked; names used as values
  (`Draw`), undeclared type names and declarations with a built-in type
  that has no value of its own are not reported.
- Ctrl-C and SIGTERM stop `forge run`, `forge trace`, `forge test`, `forge send` and `forge agent` cleanly (#643, slice 2): the first signal ends the run's work (agents, commands and sessions) within 3 seconds, then prints one stderr line or, with `--json`, exactly one envelope with `status: "error"`, `error.type: "interrupted"`, the output and cost so far, and exits `130` for SIGINT or `143` for SIGTERM. A second signal while the stop runs exits at once with the second signal's code. `test --expect` forwards each signal to its child replay and gives it 1 second after the second before killing it. `forge send` and `forge agent` now also end a background command at their normal end. A program that only computes now yields once per `for` round and once per `pure`, `task` or `flow` call, so the signal is seen before the computation ends and such programs also give way to timeouts and other requests in a server.
- Servers stop cleanly on Ctrl-C and SIGTERM (#643, slice 3): `forge serve` and generated servers stop accepting at once, end `/__forge/events` streams immediately, let in-progress requests finish for up to 1 second, then stop endpoint and webhook work, the system, commands and sessions within the 3-second stop limit, printing `Server stopped.` and exiting `0` (a stop limit exceeded or a second signal exits `130`/`143`; errors stay `1`). Requests refused after the stop answer `503`; work that outlives a webhook response is still stopped, a signal during setup ends before accepting, and storage locks are free on every way out. `Listening on` is now the last line of the start output and is printed once the port is open.
- Generated executables and agent CLIs stop cleanly on Ctrl-C and SIGTERM (#643, slice 4): they install handlers first, end background commands, agents and sessions on every way out (normal end, `retire`, `exit(code)`, error, failed setup and signal) within the 3-second limit, print `interrupted by SIGINT: <name> stopped` and exit `130`/`143` (a second signal exits at once); a signal during setup ends before work starts, a `--server` agent command exits `130`/`143`, and the REPL reads input on its own thread so a signal ends a wait for input.
  `forge agent` and generated agent REPLs: background commands of a handler can read standard input again; invalid input is an error again.
- Checker (`E168`): `forge check` now rejects a plain name read before any path
  can bind it, with the closest in-scope name or runtime namespace as a
  suggestion. Assignment reads its right side first (`x = x + 1`); handlers and
  filters are name-checked only when the event's fields are known.
- Sessions count against the run budget (#617). With a zero or used-up
  `max_cost_usd` no session starts or resumes; a saved session stays as it is
  for a later run. A session's reported cost is charged once, as it is
  reported, also when the session fails, and appears in the run summary under
  the agent that started it. When the budget is used up, the run's sessions are
  cancelled, and a session that finishes at the limit fails without a result.
- `[system] inbox_capacity` in `forge.config.toml` (#607): a positive integer
  up to the runtime channel limit (default `64`) sizing every agent's ordered
  event inbox across `forge run`, `forge serve`, `forge agent`, `forge send`,
  generated programs, warden restarts and rehydrated agents. `0`, a negative
  number, a non-integer or a value above the runtime channel limit is a
  configuration error naming `inbox_capacity`.
- Caller-bounded knowledge retrieval (#604): `knowledge.query(query: "...",
  max_tokens: 512)` is a capability call with two required named arguments and
  returns the same uncertain oracle result and `KnowledgeRecall` source as
  `recall`. Both share `KnowledgeStore::recall(query, token_budget)`; `recall`
  keeps the 2,000-estimated-token default. Tokens are estimated as
  `ceil(UTF-8 bytes / 4)`, entries are returned whole or skipped, `max_tokens:
  0` returns empty text with confidence 0, and invalid argument names or
  literal types/ranges are reported by `forge check` (runtime otherwise) naming
  the argument. `knowledge.query` is treated as an oracle everywhere `recall`
  is, including `pure` rejection, confidence dispatch, requires warnings, and
  boundary/allow-list/information-flow walking; `knowledge` is now a built-in
  capability namespace while remaining valid as a variable, parameter, or
  field name.
- Knowledge references (#604): `knowledge.list(query: "...", limit: 5)` returns
  at most `limit` matching references, best match first, as an uncertain list
  of records carrying `id`, `source` (`direct`, `interaction`, `document`, or
  `transfer`), `created_at`, `confidence` (stored), and `tokens` (estimated
  size). It never exposes entry text or an interaction's question, uses the
  same scoring, scope filter, and match confidence as `knowledge.query`, returns
  an empty list with confidence 0 when `limit: 0` or nothing matches, updates no
  access counter, and saves nothing. `knowledge.open(id: "...", max_tokens:
  512)` returns one entry's whole text in scope with its stored confidence as an
  uncertain value, updating access metadata and saving like `recall`; it fails
  with an error catchable by `try ... or` for an unknown in-scope id (another
  project scope is reported as unknown) or when the entry exceeds `max_tokens`
  (naming both sizes). Both calls validate their named arguments like
  `knowledge.query` (`knowledge.list`: `query: Text`, `limit: Number`;
  `knowledge.open`: `id: Text`, `max_tokens: Number`), cost no model tokens,
  and are treated as oracles everywhere `knowledge.query` is (pure rejection,
  confidence dispatch, requires warnings, and boundary/allow-list/
  information-flow walking). Interaction confidence is normalized to a finite
  value in 0..1 (non-finite values become 0) when learned and when
  `knowledge.list` or `knowledge.open` reads older entries.
- Knowledge superseding (#604): `knowledge.supersede(id: "...", content: "...")`
  stores a new immutable revision and marks the old entry with its successor's
  id in one write, returning the current id as exact `Text`. The new entry has
  source `direct`, confidence `1.0`, the old entry's category, and the store's
  scope. Matching the entry's own text changes nothing; matching another
  current in-scope entry links to it without a new entry; matching only a
  superseded entry stores the text anew. Unknown ids (including another scope)
  and already-superseded entries fail with errors catchable by `try ... or`;
  `knowledge.open` of a superseded id also fails naming the current id. The
  call is an effect like `learn`, not an oracle: rejected in `pure`, flagged in
  `requires`, its arguments are not information-flow sinks, and its result
  needs no confidence dispatch. Superseded entries are skipped by `recall`,
  `knowledge.query`, `knowledge.list`, and `knowledge.open`, excluded from
  ranking, entry counts, duplicate checks, export/filtered/category export,
  transfer, `forge export`, and the server mastery view, and evicted first when
  the store is full; a transfer skips an incoming entry whose id is already
  stored as superseded, a failed write leaves entries and links unchanged, and
  stores written before this field loads current. `knowledge.supersede` joins
  the no-store error naming all five knowledge operations, and endpoint/webhook
  executors use their standalone store or fail with an error.
- Warden action events (#603, #702–#704): wardens publish two reserved runtime
  events on the system bus, `WardenRestarted(warden_name, agent_name,
  instance_id, previous_instance_id, attempt, cause, retry_count)` once per
  actual replacement and `WardenEscalated(warden_name, agent_name, instance_id,
  attempt, cause, retry_count, terminal)` on escalation. Every field is always
  present; only unknown identity fields default (`instance_id` and
  `previous_instance_id` are `""`, `attempt` is `0`), and `terminal` always
  says whether the escalation stops the run.
  `cause` is lowercase (`crash`, `stuck`, `timeout`, `hallucination`,
  `contradiction`, `budget`, or `scope` for a sibling restarted only by
  scope, with `retry_count: 0`). Delivery is best effort through the 64-event
  inbox; no order is guaranteed between a replacement's `on start` and
  `WardenRestarted`; `terminal: true` is sent just before the run stops, so a
  handler may not run and the run's typed error and exit code remain the
  authority. The events do not wake suspended instances and are not counted as
  interventions. `recovery/ladder.forge` now dispatches from `Boot` only once,
  re-dispatches from `WardenRestarted`, and retires on `WardenEscalated`;
  `docs/forge-reference.md` §12 documents the schema and limits, and
  `tests/warden_events_tests.rs` covers publication and ordering.
- Trace identity and per-agent run summary (#605): trace frames for
  `llm_request`, `llm_response`, `AgentStarted`, `HandlerStarted`,
  `HandlerCompleted`, `AgentShutdown`, `agent_state_restored` and `ward_action`
  carry `agent`, `instance_id`, `attempt` and, on supervised replacements,
  `previous_instance_id`; successful calls pair `llm_request`/`llm_response` by
  `request_id` across `reason`, `classify`, `embed`, `search` and skill calls,
  while a failed or cancelled provider call leaves its `llm_request` without a
  response, keeping prompt bodies out of the trace. A new instance is attempt
  1; a supervised recreation (or a scope sibling, from its own lineage) is
  attempt + 1 with `previous_instance_id`, while a refused spawn or released
  name does not advance lineage; `ward_action` names the failed instance and
  stale wrapped
  failure signals are traced as `stale_signal_dropped`. Tasks, flow stages,
  pool task workers and skills inherit the executing agent's identity; pool
  agents and spawned children start fresh. `data.summary` gains
  `by_agent: [{agent, instance_id, attempt, llm_calls, tokens_in, tokens_out,
  cost_usd, confidence:{p50, min}|null, warden_events}]` and `outside_agent`
  with the same metrics; rows plus `outside_agent` equal the totals for calls,
  tokens, cost and warden events, while total confidence is pooled from all
  samples. `forge agent`, `forge send` and generated runtimes produce no trace
  or summary. Documented in `docs/forge-reference.md` §27.
- Engineering-team proof command and report (#586, #574):
  `bash scripts/proof-engineering-team.sh` runs every fixture under
  `tests/fixtures/engineering_team/` twice in fresh temporary directories,
  pins a mock-only config with `FORGE_CONFIG` and unsets ambient `FORGE_*`
  settings, compares each `--json`
  `data.output` with its expected file, checks the `E150`/`E044`/`E045`
  diagnostics and the `W041`-only resume check, checks the team trace for one
  warden Restart and no dropped deliveries, runs the five step scripts (the
  retry-cap check now runs in both passes), and fails if the two passes'
  observations differ. `docs/proofs/574-engineering-team.md` gives the
  capability matrix, language-enforced versus application-owned behaviour,
  ranked gaps and the per-path recommendation.
- `emit` in `fn main` is now a check error, `E165` (#532): the runtime has no
  event bus there, so the program could only fail with `emit outside agent` at
  run time. The new emit checker pass covers nested `if`/`else`, `for`, `when`
  and `match` bodies plus a session's `on progress`/`on complete` `-> emit`
  hook, and leaves agents, endpoints, tasks and flows alone; the help points at
  an agent's `on` handler or an endpoint.
- Installable `write-forge` agent skill for Claude Code and Codex (#482):
  `npx skills add ncmlabs/forge` installs `skills/write-forge/` — when to choose
  FORGE, the authoring loop (`forge init` → `forge check --json` → `forge
  explain <code>` → `forge test` → `forge run --dry-run` → `forge run --json`),
  the semantic exit codes (`0` ok, `1` error, `2` warnings only), the JSON
  envelope fields an agent reads, and the five mistakes that break most
  programs — with the one-page card copied beside it
  (`skills/write-forge/forge-card.md`, kept byte-identical to
  `docs/forge-card.md` by `tests/forge_card_tests.rs`). This is an agent skill,
  not a FORGE runtime skill: it declares no `capabilities:`, and a project that
  scans `skills/` keeps loading it without a warning or an error.
- LLM authoring benchmark harness (#483, part 2): `bench/run.sh` prompts one
  model per corpus spec — `docs/forge-card.md` as the system prompt, `spec.md`
  plus one fixed fence instruction as the user turn — extracts the first fenced
  `.forge` block, checks it with `forge check --json`, repairs at most twice
  from the previous attempt's diagnostics array (the #471 loop shape), and
  grades correctness by behaviour, not prompt text: the surviving program is
  re-run with `--record` under the mock provider, its own prompts and call keys
  are paired with the reference fixture's responses in call order, and that
  grading fixture is replayed with `forge test --expect` at zero cost — so a
  correct program scores correct whatever its prompts say, and a program with a
  different call count is reported as `program made N model calls, the spec's
  fixture has M`. Every spec is reported: pass@1, pass@3, attempts, correctness, tokens in/out per spec in
  `bench/results/<date>-<model>.json`, plus one markdown table on stdout.
  Endpoints and credentials come only from `BENCH_BASE_URL`, `BENCH_API_KEY`
  (optional) and `BENCH_MODEL`; tokens are the endpoint's own `usage` numbers
  (0 when missing or non-numeric), summed over the attempts a spec took. A flaky
  endpoint gets three tries per attempt (`--max-time 300 --retry 2
  --retry-all-errors`) and a call that still fails is recorded as
  `model call failed: <reason>` for that spec only — the remaining specs are
  still run, the results file is still written, and the run exits 0. A reply
  with no fenced block is recorded as `no .forge program in the reply` rather
  than being handed to `forge check`. `bench/run.sh --self-test` proves the loop
  offline with four fake models (`BENCH_FAKE=reference`: pass@1 = pass@3 =
  correct = 2/2 in one attempt each; `BENCH_FAKE=reworded`: the same program
  with different prompt wording, still correct 2/2, which is exactly what the
  behaviour-based grading buys; `BENCH_FAKE=broken`: a parse error first,
  so pass@1 = 0, pass@3 = 2/2, two attempts; `BENCH_FAKE=httperr`: spec 01's
  calls fail, spec 02 still scores 1/1 in the same run), and
  `tests/bench_corpus_tests.rs` runs it with `cargo test`.
  `.github/workflows/bench.yml` runs the corpus
  weekly (Mondays 05:00 UTC) and on `workflow_dispatch` over a model matrix,
  skipping entries whose endpoint secret is unset, uploading each results JSON
  as an artifact and appending its table to the run summary; the coordinator
  commits the results under `bench/results/`.
- `forge run --dry-run <file>` (#477): parse, check, and print the static
  execution plan — the cost table of every LLM operation, then an `Effects:`
  list with one `kind  location` line per side-effect site (`command`, `exec`,
  `http`, `file.write`, `session`, `spawn`) in walk order — then the line
  `nothing was executed`. No provider is built, no executor starts, no process
  runs, and no agent is spawned. `--json` reports the #475 envelope with
  `command: "run"` and `data = {dry_run, file, operations, effects,
  total_tokens_in, total_tokens_out, estimated_cost_usd}`; exit codes follow
  `forge check` (`0` clean plan, `1` errors blocked the plan, `2` warnings
  only). `forge cost` reports the same estimate with `command: "cost"`, runs no
  checker and never blocks (human output unchanged, JSON `data` gains
  `effects`). `--dry-run` conflicts with
  `--record` and refuses `--manifest` for now. Effect sites come from the
  existing `src/cost_estimator.rs` walker; token totals are unchanged.
- `forge check --manifest <forge.project.toml>` (#495): the project's declared
  skills are registered before resolving, so `skill.<name>.<capability>` calls
  type-check instead of failing with `unknown capability`. The signatures come
  from the same code path `run` uses (manifest `[skills]`, else the config
  `skill_dirs` fallback, also honoured through `FORGE_CONFIG`); no provider is
  contacted and no executor is built. With no files, the manifest's sources are
  checked exactly as `forge run --manifest` blocks on them — every source per
  file, plus the cross-file boundary check — so a project `check` accepts is a
  project `run` does not reject; explicit files are checked instead. Undeclared
  skills still fail with `E010`, and the `E160` help now names
  `forge check --manifest forge.project.toml` alongside
  `forge check --merge <files>`.
- End-of-run summary (#479): `forge run`, `forge trace` and `forge test` end
  with the run's economics and trust signals — one line on stderr in human mode
  (`12 LLM calls · 31.2k tok · $0.041 · confidence p50 0.86 / min 0.42 · 1
  warden event · 3.4s`, so program stdout stays clean) and `data.summary`
  (`{llm_calls, tokens_in, tokens_out, cost_usd, confidence:{p50, min}|null,
  warden_events, by_agent, outside_agent, duration_ms}`) in JSON mode.
  Counters come from the trace events the runtime already emits, spawned
  children and pool workers included; `by_agent` rows plus `outside_agent`
  reconcile to the totals and run confidence is pooled from all samples; a
  zero-LLM run reports `0 LLM calls · 0 tok · $0.000` with no confidence
  spread, and `FORGE_LOG_LEVEL=quiet` silences the human line. Documented in
  `docs/forge-reference.md` §27.
- Resolution checker (#496): `forge check` now rejects a plain call to an
  undeclared `task`/`pure`/`flow`/`pool` (`E160`, with a closest-name hint),
  a match arm that can never match a scrutinee whose values are statically
  known (`E161` — `classify ... into [labels]`, a producing function whose
  every `give` is a Text literal, or a declared type constructor), and a tag
  pattern that differs from a known value only in case (`E162` — tags compare
  exact text). Scrutinees with unknown value sets are never flagged. The pass
  is `src/checker/resolution_checker.rs`, with `BUILTIN_CALLS`/`BUILTIN_TYPES`
  listing what resolves; codes are registered in `src/diagnostic_codes.rs` and
  documented in `docs/forge-reference.md` §17 and `docs/forge-card.md` §6. The
  corpus scan found three real bugs — a missing `pick_random` in the
  tic-tac-toe example, a missing `repo_config_for` in the standalone dev-cycle
  build, and event handlers called as functions in forge-sensei — all fixed
  here.
- JSON output envelope and semantic exit codes (#475): every in-scope command
  (`parse`, `check`, `explain`, `run`, `trace`, `test`, `cost`, `build`,
  `export`, `import`, `inspect`, `send`, `wake`, `store`) accepts a global `--json` /
  `FORGE_OUTPUT=json` and prints one envelope
  (`{status, command, data, context, next_steps, warnings, cost, error,
  duration_ms}`) on stdout. `--fields a,b` trims `data` to the listed keys,
  `run --json` reports the program's `say` output in `data.output` instead of
  stdout, and `cost` carries the run's LLM spend. `serve`, `agent`,
  `agent-inspect` and `fleet` report `{"type":"unsupported"}` and exit `1`.
  Documented in `docs/forge-reference.md` §27.
- LLM authoring benchmark corpus (#483, part 1): `bench/specs/` holds 30
  natural-language specs (10 easy, 12 medium, 8 hard) covering tasks, pure
  functions, flows, confidence dispatch, `match`, agents, states, `requires`,
  events, pools, wardens, contracts, systems, `command`, knowledge and spawn —
  including four specs where a `command` result is the deterministic gate
  before any oracle decision (#484). Each spec ships a `spec.md` the model
  receives, a `reference.forge` that is never shown to it, the recorded
  `reference.forge.fixtures.json` + `expected.txt` produced by
  `FORGE_CONFIG=bench/mock.config.toml forge run reference.forge --record`, and
  a `meta.toml`. `tests/bench_corpus_tests.rs` enforces the shape: every
  reference checks with zero diagnostics and replays to its expected output
  offline, exactly 30 specs in the 10/12/8 spread. The model-running harness
  (pass@1, pass@3-repair) is part 2.
- Deterministic command gate (#484): new checker pass and error code `E150` —
  a `command`/`exec` result may not reach `give`, an `emit` argument, or a
  `reason`/`classify` prompt before the body checks `x.success` /
  `x.exit_code`, so a failed command can no longer be overruled by an oracle
  verdict (#431). Branching on the exit status also satisfies the `uncertain`
  gate for command output, so `give result.stdout` under `if result.success`
  needs no second `when result.sure`. `forge explain E150` and the reference
  (§17/§18) document the rule and its limits; the weekly derived-surface audit
  now aborts when its `git log` grounding command fails (found by E150).
- `forge init <dir>` (#481): scaffold a runnable project from a template —
  `pipeline` (default), `agent`, or `webhook-bot`. Each writes
  `forge.project.toml`, a mock-default `forge.config.toml` with a commented
  real-provider block (`${ENV}` references only), `main.forge`, a recorded
  `main.forge.fixtures.json`, `expected.txt`, `.gitignore`, and an `AGENTS.md`
  pointing at the card and the CLI loop. All three templates pass
  `forge check` with zero diagnostics and `forge test --expect` on a fresh
  scaffold, at $0 (mock provider). `--dry-run` lists the files and writes
  nothing; a non-empty directory is refused with exit 1 unless `--force`.
  Templates live in `templates/init/<template>/` and are embedded with
  `include_str!`; `{{name}}` is replaced by the directory's base name, which
  must be a valid project name — `[A-Za-z0-9_-]` plus a non-leading `.` —
  otherwise the run exits 1 before writing anything. `--force` also refuses to
  write through a symlinked template path. `forge init --json` reports the same
  file list in the #475 envelope.
- `docs/forge-card.md` (#480): the one-page FORGE card for agents — syntax
  traps, the determinism boundary, uncertainty dispatch, one idiom per
  primitive, the common checker errors, and where to go next. Every fenced
  `forge` block is extracted and checked in CI by `tests/forge_card_tests.rs`,
  and the card is capped at 300 lines; `llms.txt` at the repo root is the
  machine entry point.
- Diagnostic error codes (#474): every diagnostic now carries a stable code
  (`Exxx` errors, `Wxxx` warnings) from the registry in
  `src/diagnostic_codes.rs`, and `forge explain <code>` /
  `forge explain --list` document each one with a `Wrong:`/`Right:` example.
  Conformance cases assert on `error_code` and `docs/forge-reference.md`
  gains a "Diagnostics and Error Codes" section.
- `forge run --record` and `forge test` (#478): record every provider response
  into a per-program JSON fixture file (`<program>.fixtures.json`, or an
  explicit path) and replay it offline. Replay never calls a provider and
  reports zero tokens and zero cost; a call with no recorded response is a hard
  error naming the provider, the prompt head, and the file to re-record.
  `forge test --expect <file>` also asserts the replayed output matches the
  file (trailing whitespace ignored) and prints a line diff on a mismatch.
  Recording starts from a clean fixture file, so a zero-call run leaves no
  stale file behind. Single-file runs only — `--manifest` is rejected.
- Surface-audit rework (#449): the derived-surface drift audit is now driven
  by the FORGE agent `workflows/surface-audit.forge` via `forge send`, on a
  zero-cost OpenAI-compatible provider selected with `FORGE_CONFIG` +
  `FORGE_PROVIDER` (replacing the retired `claude -p`/Anthropic invocation).
  The weekly cron is restored and skips neutrally when no provider endpoint
  is configured.
- `[llm.routing]` accepts provider chains per phase (#503): a routing value is
  either one provider name (`plan = "deepseek"`, unchanged) or an ordered chain
  (`plan = ["deepseek", "glm"]`) tried primary-first, falling through to the
  next entry when a provider fails. An empty chain, or a name that no
  `[providers.*]` entry defines, is a startup error naming the phase, the
  unknown provider, the known providers and the next step — never a silent
  fallback to the default or mock provider.
- Clone-dev v1 retrospective (#373): `docs/clone-dev-v1-retrospective.md` —
  proof-run metrics (3.48-min merge, first-try CI, novice→expert mastery,
  $0.23 cost), the defect harvest and lessons for v2; roadmap Layer 3 moved
  to v1 complete. Closes epic #292.

### Changed
- A wake of a warden-supervised agent with no live instance now goes through
  its warden (#737): `mode: wake` schedules, correlation routing and webhooks
  ask the supervising warden to start the agent with its usual state claim,
  `max_agents` limit, run owner, tracer, cost tracker and skills; the warden
  answers with the new instance's handle and the bus read guard of its
  registration, so the event is published under that guard and a quick exit is
  not mistaken for a second wake. The wake handle reports the new instance
  (`webhook_received.rehydrated` is `true`) with its restored memory keys
  (`schedule_rehydrated.memory_keys_restored`). The wake-started instance is
  attempt 1 with a fresh lineage, starts with a clean per-agent retry count and
  backoff streak as after `release` while the warden-wide `max_retries` window
  keeps counting, and is an ordinary supervised agent from then on. A wake
  releases admission while it waits for its warden, so a slow warden does not
  hold up other agents. The wake is refused, each with its own text, after an
  escalation
  (`agent '<name>' was escalated to a person and cannot be woken`), while the
  agent waits for its restart (`agent '<name>' is restarting and cannot be
  woken yet`, including an ended instance whose end the warden has not handled
  yet), when `max_agents` is reached (a restart is not refused for that, as
  before), or when the run has stopped
  (`agent '<name>' is supervised by a warden whose run has stopped`). A
  webhook answers `503`, repeatable, for a restarting agent and the same
  response as before for the other refusals; a schedule records the reason as
  its error and a correlation logs it as before. Running out of time while
  asking a warden has its own message (`agent '<name>' did not get an answer
  from its warden within the wake bound`) and a webhook still answers `503`.
  Under `forge serve` and in generated servers a warden whose agents have all
  ended stays until the server stops, so later wakes still go through it;
  under `forge run` the warden ends with its agents as before.
- Stuck detection and `nudge` (#594): the similar-responses and
  unchanged-memory signs now count only when every turn in the window
  handled the same input (same event, same field values), so an agent that
  handles different events without writing memory is no longer reported as
  stuck; the low-confidence signs are unchanged. A `nudge` on a running
  instance is now a hint, not a restart: the instance keeps its memory and
  attempt number, its turn history restarts, and its next `reason` prompt
  (including in a task or flow stage it calls; a pool worker does not take
  it) starts with one fixed line telling it to try a different way. Stuck
  and low-confidence reports about turns from before the nudge are dropped,
  so one episode produces one intervention and the next one counts as the
  second. Scope
  `downstream`/`all` hints the running siblings too, `after N` and
  `max_retries` still count as before, and a `nudge` on an ended instance
  still restarts with the backoff pause.
- Warden restarts pause between consecutive failures of the same agent (#880):
  the first restart is immediate, then the pause doubles from 100 ms up to
  10 s, and 10 s running without a failure resets the streak. The agent has
  no running instance during the pause and stays in the snapshot's
  `managed_agents`, `WardenRestarted` is published when the restart happens,
  and `after N` / `max_retries` counts still happen at the failure. Scope
  siblings restart together after the pause only while they are still the
  same running instance captured at the failure; a queued `Shutdown` wins
  over a restart that becomes due.
- Storage now uses `redb` 5.0.1 instead of 4.2.0; existing stores open and
  read unchanged, with no migration. **Before upgrading on Linux, stop every
  `forge` process that uses the same storage:** an older `forge` does not see
  the lock of the new one, and both writing at once can damage the store (#862).
- **Breaking: E020 is checked in endpoints, task `if fails` and agent `if stuck`
  (#871).** An oracle result, alias, indexed or loop value that reaches `give`
  without `when`/`match` is an `unhandled uncertain` error, and inline oracle
  `give` is E021; bind the result to a name, then `give` it in a `when` or
  `match`. Code after `retire` is not checked. The boundary check (`E05x`)
  now also covers `if fails` and `if stuck`, the spawn check (`W080`) also
  covers endpoints and `if stuck`.
- **Breaking: model answers carry a measured confidence or none at all
  (#814).** The wording-based estimate (0.85, less for hedging) is gone.
  `reason` and `classify` use the geometric mean of answer-token
  probabilities, or are **unknown**: `sure`, `unsure` and `unreliable` do
  not match, so `else` runs. That covers Anthropic, other providers without
  probabilities, `logprobs = false`, and skills after the first tool call.
  `assumed_confidence = <0..1>` in `[providers.<name>]` fills only unknown
  values; an off-list `classify` label is 0.0, the mock provider reports
  0.85, and a refused `logprobs` request gets one retry without the field.
  The trace records the number or `null` with `confidence_origin` (and
  `confidence_reason` for unknown); recordings keep v1 estimates and store
  value and origin from now on. A three-part `when` chain
  (`sure`/`unsure`/`unreliable`) with no `else` on a value that can be
  unknown warns as `W020`. An older FORGE cannot read agent memory that
  holds an unknown confidence.
- **Breaking:** `when` lines on the same level in `fn main` and endpoints are one block, as in a
  task: only the first match runs, also when the lines ask about different
  values (#863). Before, each line was a block of its own. To test two values
  independently, put another statement between the lines.
- `forge send`, `forge agent` and generated agent commands now refuse saved
  agent state they cannot read instead of silently starting fresh and
  overwriting it (#854). A damaged memory value, an unknown stored lifecycle
  state (for example after a state was renamed, or saved from the wrong
  `states` block), or a failed read makes every dispatch fail before any
  handler runs, with the same error every time naming the key, the reason,
  and the storage file (`store.redb` for `forge send` and `forge run`,
  `server.redb` for `forge serve`, which also holds other data of the
  server). A storage file that cannot be opened at all stops a generated
  agent command the same way. To go on, correct the program, or move the
  named storage file away to start without saved state; it holds the state
  of every agent using it. The stored values stay unchanged after a refusal.
  Valid saved state behaves as before.
- Unix: `command`, `exec`, skills and sessions now start in their own session
  and process group (`setsid`), with SIGINT and SIGTERM reset to the default
  action and an empty signal mask. A stop, timeout, cancel escalation or
  forced session end sends SIGKILL to the group. Cancel, budget and timeout
  session stops send SIGINT to the group, wait `cancel_timeout_secs` and then
  SIGKILL it; when a stop was requested, the group is killed before the leader
  is reaped, so a child that ignored SIGINT does not survive a leader that
  exited on it. A command or session that ends by itself still lets detached
  children go, background commands keep program stdin, and the second signal
  closes new starts, waits at most 1 second for starts already in flight, then
  SIGKILLs live groups (#643 slice 5).
- Library callers: `wire_server` returns `WiredServer` and `ForgeServer::run` takes a shutdown future (#643).
- Conditions on state transitions are now evaluated at runtime and checked
  (#835). A `when` condition sees only `memory.<field>` (no handler
  parameters, locals, `lifecycle` or state names) and runs when
  `transition to <to>` executes, on the memory at that moment: earlier
  handler writes count, later ones do not. Only edges from the current state
  to the target are tried, in declaration order; the first unconditional or
  true condition permits, while a condition error or a value that is not sure
  ends the handler wherever the condition sits in the list. If every
  matching edge is false the handler fails at runtime with an error naming
  both states and the position of each false condition; the state is
  unchanged, the rest of the handler does not run and earlier memory writes
  stay, including persistent ones. A state changed by another task while the
  condition was evaluated also fails the transition. Conditions never call a
  model, cost nothing and leave `lifecycle` as the handler sees it unchanged.
  `forge check` reports `E046` for a bare name (with a `memory.<name>` hint
  when a bound agent has that field), a capitalized name that is not a
  declared variant, or `memory` used other than as `memory.<field>`
  (`memory`, `memory["x"]`, `(memory).x`); `E047` when a bound agent does
  not declare the field (each lacking agent named, also after merging
  files); `E048` for a model call, effect, `try...or`, `skill` or a pool;
  and boundary errors (`E058`–`E061`) for symbols the file may not use.
  Existing programs that wrote bare memory names in transition conditions
  now fail to check and must change from
  `waiting -> playing when player_count == 2` to
  `waiting -> playing when memory.player_count == 2`; fixtures and examples
  are updated.
- Computations keep at most the lowest confidence of their inputs: value
  methods, pure built-ins (`text.to_number`, `text.replace`, `toml.parse`,
  `json.parse`), `pure` calls, templates, comparisons, `not` and record
  constructors, with computed lists/arrays/records capping fields and elements
  too, while containers built from parts keep each part's confidence (#827).
- A `POST` with `Content-Type: application/json` and a non-empty body that is
  not valid JSON now gets HTTP `400` (#821); an empty or whitespace-only body
  still runs the endpoint without parameters.
- `text.to_number(s)` now raises a runtime error when `s` is not a number
  (optional sign, digits, fraction and exponent with surrounding white space;
  empty text, `NaN`, `inf` and `infinity` are rejected) instead of returning
  `0.0`, naming the function and showing the text shortened to 80 characters.
  Use `try text.to_number(s) or 0` to get the old default explicitly; inside
  `pure` the error leaves the function and the calling `task` catches it with
  `try ... or ...`. `toml.parse` / `json.parse` still return a zero-confidence
  value on unreadable input and `text.replace` accepts any text.
- Duplicate top-level declarations in one file are now refused (`E170`): a
  repeated top-level name (across any declaration kind), a second `system` or
  a second `fn main` reports an error on the later declaration's name (the
  `fn main` header), naming the kind and the line of the first. The rules match
  what composing several files already refuses; programs that passed the check
  before may now be refused (#807).
- The README now describes the language as it is today (#812): what FORGE adds
  compared with a general-purpose language and where it does not fit, a quick
  start with `forge init`, and programs that a test checks on every change.
- A `session` expression now succeeds only when the session ends `done`
  (#775). A failed or cancelled session fails the expression with the
  session's stored error (`session cancelled` when it has none) instead of
  returning the empty default `AgentResult` and running `on complete`;
  `try session ... or ...` catches it, while the run budget stays uncatchable.
  Progress events that arrived before a failed or cancelled ending are still
  delivered to `on progress` until the first failing hook, which ends delivery:
  a catchable hook error does not replace the session's error, an uncatchable
  one (`BudgetExceeded`, `InboxOverflow`) does, and after the run budget is
  used up no further progress is delivered; a `done` session without output
  keeps the default result and a done session with verification contradictions
  is unchanged. Programs that relied on the empty result now get an error; use
  `try session ... or ...` as the remedy.
- Handler parameters are now checked against the fields of their declared
  event (`E169`): `forge check` reports one error per parameter that the event
  does not declare or that has another type, plus repeated parameters, on the
  parameter's span, naming the event and the parameter; the help lists the
  event's fields and says to declare the field in `event X` or remove the
  parameter. A subset in any order stays valid. The `event` declaration is the
  contract: fields that only arrive from a webhook body, an undeclared `emit`
  label, extra inbound `correlate` fields or `forge send` must be declared,
  while runtime-added `prompt: Text` for a spawn schedule,
  `request_id: Text`/`approved: Bool`/`comment: Text` for a declared
  `ApprovalResponse`, and `argN`/`arg_N` are allowed without a declaration. A
  pool or dispatch handler is checked when its name is a declared event;
  handlers whose event name is not declared (`start`, timer `.expired`,
  undeclared pool and dispatch names) are not checked. Works across files with a
  manifest, and reserved warden events stay `E167` only. Programs that passed
  the check before may now be refused (#787).
- `correlate ... emit: E` is now checked by `forge check`: an undeclared `E`
  is `E138`, an emitted event without an `on E` handler in the agent is
  `E135` for both `mode: wake` and `mode: spawn`, a correlate without `emit:`
  and without an `on <inbound event>` handler is also `E135` in either mode,
  and each field declared by `E` that the inbound event lacks or declares with
  another type is `E139`; a reserved warden event name stays `E166` only.
  Correlation dispatch now checks registrations sorted by event, agent name
  and field, so when several agents have a stored row for the same value the
  same one is always woken. Programs that passed the check before may now be
  refused (#781).
- A supervised agent's `if stuck` recovery body now runs before the warden is
  told: no `Hallucination` or `Stuck` signal is sent until the body ends
  normally or with `give`, after state is persisted and emitted events are
  delivered; `give` keeps its value and `retire` sends nothing. The body uses
  the handler limit (`FORGE_HANDLER_TIMEOUT_SECS`, 60 s by default); a
  supervised recovery that waits longer, such as one waiting for a person,
  needs a higher limit. Unsupervised recovery is unchanged (#692).
- An event that does not fit a full agent inbox now ends the run with the
  terminal `InboxOverflow` error (`event`, `target`, `instance`, `capacity`,
  plus the partial-delivery counts in its message) instead of being silently
  dropped (#607). The emitter never blocks and accepted deliveries to other
  subscribers stay; `forge run` stops the agents in order and exits `1` with
  tracing on or off, `try ... or` does not swallow it, warden policy does not
  run for it, a warden restart does not clear it, and `--json` reports it as a
  runtime error. A `where` filter runs in the agent, so an event it would
  refuse also takes a place in the inbox; task-history statistics use an
  internal fixed-capacity subscription and never count as an inbox. HTTP
  webhook, approval and endpoint ingress is the exception: a full inbox answers
  `503`, an `emit` in an endpoint fails that request with `503` and the same
  `InboxOverflow` text, the server keeps running and nothing is recorded as
  terminal. A closed inbox (retired listener) is unchanged and is not an
  overflow.
- Schedule cron parsing and next-fire evaluation now use croner 4; the pinned behaviour is unchanged, but croner 4 rejects non-standard shorthand steps such as `5/5` (`5-59/5` is accepted) (#672).
- Servers (`forge serve` and generated server binaries) now open every declared
  knowledge store before listening or starting an agent, keep them alive for the
  server's lifetime, and refuse to start on a damaged store; endpoint `recall`
  and mastery use the first declared store, with one stderr line naming it when
  several distinct stores are declared (#721).
- Declarations that resolve to one knowledge store file with conflicting
  effective `max_entries` (default 10,000) or `retention` (default none), or
  with a different `project_id`, now fail with a storage error instead of
  adopting one declaration's limits; the store directory is created when the
  store is opened at agent or server start (#716).
- A filtered spawn (`with knowledge where`) whose child declares the same
  resolved store as its parent is refused before any option or worktree is
  created (#716, #711). The `RuntimeError::Storage` message names the child
  and store and says to drop `with knowledge where` (the child already sees
  every entry) or give the child its own store.
- `WardenRestarted` and `WardenEscalated` are now reserved event names (#603,
  #702): declaring, emitting, or correlating on either fails `forge check`
  with `E166`, and a handler for one must use only schema fields with exact
  types and no repeated name or fails with `E167`. The runtime publishes both
  events; programs subscribe to them and handle them with `on`. The schema and
  limits are in `docs/forge-reference.md` §12 and §17.
- A terminal error now stops the whole run's work inside one 3-second
  deadline; work still inside a blocking call at that deadline is reported on
  stderr as outstanding instead of being presented as stopped (#613).
- Parallel flow stages abort their siblings when one fails, and the earliest
  declared failing stage's error is the one returned (#639). A wave never stops
  the run: the agent hosting the flow keeps and returns the typed error, and
  one bounded drain covers the stages its abort cancelled (#655). When a stage
  declared before the failing one is inside a synchronous call, that drain is
  waited for before the run's stop starts, so the stop can take two deadlines
  (about 6 seconds) in that case.
- A stopped run refuses new work: `spawn`, flow waves, pool workers and
  fallbacks, `exec`/`command`, late webhook wakes (answering `503`) and late
  schedule fires no longer start or publish (#613).
- MSRV raised from 1.89 to 1.90; `redb` updated to 4.2 (#463).
- `forge check` now exits `2` (not `1`) when a file has warnings but no errors,
  and other commands use the same semantic table: `0` success, `1` error,
  `2` warnings-only, `3` partial, `10` needs-input, `11` async-pending (#475).
  Human-readable output is unchanged.
- `forge-principles.md` is now published (previously gitignored); `llms.txt` links it (#497).
- Roadmap reset to v0.3 — Agent-Native FORGE (#473). The previous roadmap is
  archived at `docs/archive/roadmap-v3.md`. The generator/toolkit, WASM and
  dev-system tracks are deprecated (see roadmap).
- Dependency batch (#667): clap 4.6.7, pest and pest_derive 2.9.3, chrono
  0.4.45, dirs 7 (also in the manifests `forge init` generates) and tower-http
  0.7.1. tower-http 0.7 relaxed the CORS `Vary` defaults
  (tower-rs/tower-http#674): the HTTP server no longer sends the three-header
  `Vary` for the wildcard CORS config and sends `vary: origin` for a configured
  origin list; the `Access-Control-Allow-*` headers are unchanged.

### Removed
- Fixture static assets orphaned by the static-serving removal (#485 cleanup):
  `tests/fixtures/{wiki,sentinel}/static/` and the `/static/…` `<link>`/`<script>`
  tags in those fixtures are gone, the observer fixture's `home()` answers a
  short `Text` page instead of redirecting to the deleted Observer SPA, and the
  e2e specs for the Observer SPA, theme toggle and copy buttons are deleted.
- `forge serve --watch` hot reload (#485 step 3): hot reload belongs to the app,
  not the language. The flag still parses
  (hidden) and exits `1` with "`forge serve --watch` was removed in v0.3: hot
  reload belongs to the app, not the language (see CHANGELOG, #485)";
  `src/runtime/watcher.rs`, the `/__forge/reload` SSE endpoint and the `notify`
  dependency are gone with it. Run your own dev loop around `forge serve`. The
  Observer SSE stream (`/__forge/events`), `/__forge/inspect/*`, webhooks and
  the wake service are unchanged.
- Static file serving (#485 step 3): `[server.static]` and the
  `FORGE_STATIC_ROOT` override are gone. A config that still carries the table
  fails to load with "`[server.static]` was removed in v0.3: serve static files
  from the app or a web server (see CHANGELOG, #485)" — as does a stale exported
  `FORGE_STATIC_ROOT` (same message naming the variable) or an embedded config
  handed to `forge build --embed-config` — instead of silently serving nothing;
  the root `static/` directory (CSS, JS, logo, demo page) is deleted. Serve
  assets from the app, a static host or a reverse proxy — HTTP `endpoint`
  routes, webhooks and introspection are untouched.
- `asset()` (#485 step 3): the URL helper left core with static file serving.
  A call to it is now an `E160` undeclared call whose help is "`asset()` was
  removed in v0.3 with static file serving (see CHANGELOG, #485)". Build URLs
  in the app, or inline the literal path.
- Clone-dev left core (#505, part (c) of #487); it now lives in
  ncmlabs/forge-clone-dev. Deleted: `src/runtime/clone_dev_config.rs` and the
  `config.load_clone_dev(path)` built-in, the `$FORGE_CLONEDEV_CONFIG` startup
  overlay in `ProviderRegistry::from_config`, `workflows/clone-dev/`,
  `workflows/dev-cycle/`, `workflows/dev-cycle.forge` and the clone-dev test
  suites and fixtures. `[llm.routing]` chains from `forge.config.toml` (#503)
  are unchanged and are now the only routing source. Naming
  `config.load_clone_dev` in a `use` block now fails `forge check` with `E010`
  (unknown capability), whose help line points at ncmlabs/forge-clone-dev (a
  `clone_dev` skill); an inline `config.load_clone_dev(...)` call still passes
  the checker and fails at runtime.
- Showcase examples moved to ncmlabs/forge-examples (#488); test fixtures
  relocated to `tests/fixtures/`.
- forge-sensei moved out of core to ncmlabs/forge-examples, pinned to v0.2.x
  (#485 step 1). Its `.forge` programs stay here as test fixtures:
  `workflows/forge-sensei/` is now `tests/fixtures/sensei/` and
  `workflows/forge-sensei.forge` is now `tests/fixtures/sensei.forge`, so the
  build, http-server, resilience, checker and parser suites keep their coverage.
  Deleted with it: the served `workflows/forge-sensei/static/` assets,
  `docs/forge-sensei.md`, the `scripts/*sensei*.sh` install/pretrain/assess
  tooling (and `scripts/pretrain-toolkit.sh`, its curriculum), the
  `sensei_live_tests` suite, and the CI "Install script E2E (Linux)" step.
  No `src/` behavior changed; `html.*`, `markdown.*`, `[server.static_files]`
  and `serve --watch` are untouched and are removed in later #485 steps.
- The `Html` type, its auto-escaping and the `{!expr}` raw interpolation
  (#485 step 2). `Html` is no longer a built-in type name: `-> Html` or
  `needs x: Html` now fails `forge check` with `E164` (unknown type `Html`),
  whose help says the type was removed in v0.3 and endpoints return `Text`.
  Template strings no longer escape anything, so `{expr}` inserts the value
  verbatim, and `{!expr}` is rejected by the checker with `E163` — the syntax
  stays in the grammar so `{!x}` cannot silently parse as the negation
  `{ !x }`; write `{x}` instead. An endpoint that used to answer `text/html`
  answers `text/plain` unless it sets `with content_type: "text/html"`.
  `E163`/`E164` are new codes in the resolution-checker range and are
  documented by `forge explain`.
- The `html.layout`, `html.escape` and `markdown.render` built-in capabilities
  (#485 step 2), `src/runtime/html.rs`, `src/runtime/markdown.rs` and the
  `pulldown-cmark` dependency. Naming any of the three in a `use` block fails
  `forge check` with `E010` (unknown capability) and a help line pointing at
  the CHANGELOG; return `Text` and build the markup in the program.

### Fixed
- `forge build` works with a downloaded release binary (#916). The generated
  crate asked crates.io for a `forge` package, a name that belongs to another
  project; it now depends on this repository at the tag of the binary's
  version. Binaries built from a source tree keep using that tree.
- A locked worktree is no longer deleted (#913). When `git worktree remove
  --force` fails and git's own `locked` record is present, nothing is deleted
  or pruned: the worktree stays with a warning naming the path and counts as
  outstanding, also when the record cannot be read. A creation whose failed `git worktree
  add` left git's own lock still rolls back its directory and branch. A refused
  `isolate worktree` for a branch checked out elsewhere now keeps git's first
  error, naming the worktree that uses the branch.
- Detached-agent tracking is scoped per run owner (#651). The detached
  handles, finished results, terminal-error slot and closed state live once
  per run owner (and once for work with no owner) inside the instance
  registry, so two runs sharing one registry no longer consume each other's
  detached children or close each other's tracking. A terminal stop drops
  the stopped owner's entry and a normally ending run closes its own, so no
  entry stays behind for a run that has ended. A detached agent without a run
  owner (library use only) is no longer waited for or read by any run.
- A worktree is no longer removed while a process is still running in it
  (#904). Every child process started in a worktree reserves its resolved
  working directory before the start and keeps the reservation until no
  member of its process group is left on Unix (on Windows, until the leader
  exits). Removing a worktree closes it to new processes, waits for the
  reservations inside it up to the 3-second stop limit, then removes it; a
  process group still holding it at the limit leaves the worktree in place
  with a warning naming the path and counts as outstanding at the stop. A
  removal that fails is reported the same way with its path and never counts
  as done; a path that cannot be inspected is a failed removal. Removal trusts
  git's answer: a successful `git worktree remove` ends it without deleting
  anything more, so a directory recreated afterwards stays; only a git removal
  that reports failure deletes the directory directly and prunes its metadata.
  Git removal runs with closed standard streams and a 30-second limit; a
  timeout or start failure leaves the worktree behind with the warning and as
  outstanding. Across FORGE processes, a creation takes an exclusive file lock
  per name at `.forge-data/worktrees/.locks/<slug>` before the directory is
  made and holds it until the worktree is really removed, also while left
  behind; a second FORGE process that wants the same name gets the collision
  error, the lock file itself is never deleted, and the system releases the
  lock when its process dies. An old removal only touches the worktree it was
  started for, so it never removes or changes a worktree recreated at the same
  path; creating one is refused while an old worktree there still has a
  reservation or exists, and succeeds after it is removed. Creating a worktree
  is one operation: starts in it are refused until it is complete, a start and
  a creation cannot slip past each other's check, a start whose directory does
  not exist is refused as not found even if it is about to appear, it is tracked as cleanup of the run owner so a stop
  waits for it and removes a worktree the stopped run dropped, and a cancelled
  creator finishes creation and removes the worktree again. A missing branch
  is made in its own `git branch` step and the add is retried; rollback deletes
  only a branch from that step with `git branch -d`, so a branch with commits
  of its own, one checked out elsewhere, or one made by someone else stays and
  the refusal names the branch in the creation error (a folder or branch that
  already existed stays). When the rollback of a failed creation fails, the
  creation error names the path or branch it could not clean up and the
  failure. A command keeps the working directory the caller
  gave it: FORGE never resolves or rewrites it for the spawn, resolves a
  canonical directory only for a reservation while some worktree is active,
  and then refuses a directory it cannot resolve; otherwise the spawn reports
  it (including `in ""`).
  Foreground commands, flow stages, pool workers, skills, background commands
  and sessions are covered. `retire "name"` asks the target first — it looks
  the instance up by alias only (a spawned agent binds an alias only when `as`
  gives one, a system agent binds its system binding's alias, and a
  warden-managed agent has no alias; a declaration name never matches), lets
  it finish the handler it is in,
  deliver its events and save its state, and ends it like a plain `retire`
  once that result is settled, not waiting for cleanup; only a target that has
  not ended at the stop limit is cut off, an agent naming itself retires
  normally, and a target that still cannot be ended is an error that stays
  registered. A target that had already decided its result (an exit or a
  startup rejection) keeps it when cancelled during `finish_run` or startup
  error handling; a target cut off before deciding anything closes its inbox
  and forgets its owned instance. An agent or session without its own
  `isolate` holds an inherited worktree, and the last holder removes it after
  the owner ends (#902); a session still live at program end keeps its
  worktree, also when it inherited it from an agent, and stays stored
  `running`, while an accepted stop stores `cancelled`, gives up its lease,
  and the last holder removes the worktree. A stop shares one limit between
  sessions and owners, and starts the session stop together with an awaited
  system stop so the system cannot leave the sessions no time. Known limits: a
  command that changes directory itself (`sh -c "cd ..."`) is not recognised,
  a process that moves itself into another session or process group is not
  seen as holding the worktree, a command that another FORGE process starts in
  this worktree is not seen, and somebody who works by hand in
  `.forge-data/worktrees` is not protected.
- A warden's `stop_agents` keeps a budget, exit or retry-limit error of an
  agent that ended at the same moment as another agent's storage error;
  storage errors keep precedence (#904).
- An isolated agent's worktree now covers all of its relative file and process
  operations (#902): `file.read`, `file.write`, `learn from document`, `exec`,
  `command` (in the foreground and background, including a relative `in "dir"`) and skills run in the worktree, while absolute paths
  stay as written and error messages keep showing the path the program wrote.
  Pools, tasks, sessions and spawned agents started without their own
  `isolate` inherit the caller's worktree; a session or child that inherits it
  holds the worktree, and the last holder removes it (#904). FORGE's own
  storage (`data`, memory, knowledge stores, traces and `.forge-data`) and the
  file of `retire with knowledge export` stay where the program was started.
- Under `forge serve` and generated servers, a data store (`server.redb` for
  `forge serve`, `store.redb` for generated servers) or wake-secret store
  (`store.redb`) that is configured (`FORGE_STORAGE_ROOT`, `[storage] root`, or
  for the data store of a generated server a declared knowledge store path) or
  already exists and cannot be opened — in use, damaged, another file-format
  version, or no permission — now stops the server before it listens with one
  `Error:` line naming the root and exit code `1`, as in `forge run`. With
  nothing configured and no store yet, a default `./.forge-data` directory that
  cannot be created or written still lets the server start without storage and
  print the existing warning (#903).
- Skill calls now work in systems under `forge run`, in agents started with
  `spawn`, and in pool task workers, agent workers and fallbacks (#900): each
  path receives the caller's skill executor, including nested calls such as a
  pool task started by a spawned agent. A model skill's call is billed once
  toward the run total and budget, and only its model request and response
  events carry the calling agent's identity. Skills called by an isolated
  agent run in its worktree, like its `command` calls.
- Stopping a run no longer leaves work behind (#665): a flow wave under a
  stopped owner ends within its existing bound — a stop landing while the
  wave is joining arms the bound from the join wait itself — a terminal
  stage error (budget, exit, overflow, retry limit, storage, or duplicate
  state) wins over any other failing stage's error, `retire` and a refusal
  because of the stop win over an ordinary one, declaration order decides
  within one class, and, under `forge serve` / `forge send`,
  aborted stages are drained before the error returns; a background command
  is never started without its output readers and a stop landing while it
  is registered kills it and removes the registration; a due schedule does
  not fire after the wake service is stopped; a warden panic under a stopped
  owner is not handled as a crash, early returns abort the remaining agents,
  and a refused spawn with an open owner does not seal it.
- A second `needs` line after the first in `task`, `pure`, `flow` or a flow
  stage now reports ``only one `needs` line: write `needs tags: Text[],
  target: Text` `` with the combined line; a second `gives` line and `needs`
  after `gives` are reported the same way (#886). If the combined line would
  not be valid, the error stays as it was.
- Diagnostics have a fixed order (#890): by file in the order given, then
  position, then code, then message, in both human and JSON output. Lists
  inside messages have a fixed order too, so repeating `check`, `cost`,
  `parse`, `schema`, `run --dry-run` or `build --dry-run` changes only the run
  times. `forge build` names the file an unknown capability is in, not the
  first source.
- A fatal stored-state error while `forge serve` or a generated server's system
  takes over its initial agents' stored state — a corrupt or unreadable stored
  value or a second live instance of a stateful declaration, supervised agents
  included — now stops the server's work within the stop limit, prints one
  `Error:` line naming the key or agent, and exits `1` without reporting readiness
  (`Listening on`) before start completes (#615). After start, a fatal state
  error still stops the system and is reported on stderr while the HTTP server
  stays up, and later wakes answer `503`; other start errors are unchanged.
- Pool agent-worker positional arguments stand for one list of names: a
  declared event's fields in declaration order, also when the handler
  declares parameters; otherwise the handler's parameters in order
  (`helpers("ask", "hi")` and `helpers.send("ask", "hi")`, every strategy, in
  `forge run`, `forge serve`, `forge test` and built programs). Each argument
  binds to its name and to `arg_N` (`arg_0`, `arg_1`, ...), so a handler with
  a subset of a declared event's fields can read the others as with `emit`.
  The count is checked against the same list, and only if the handler
  declares parameters: a wrong count is `E174` in `forge check` for a literal
  event name (including a parenthesized name, while a call with no event name
  uses the `default` handler) and a runtime error otherwise, naming the
  handler and the expected and given counts. A handler with declared
  parameters is now refused with a wrong count even if it reads only `arg_N`,
  so such a program has to change its call or drop the parameters. Argument
  values keep their types as in a direct call.
- Under `forge serve` and in built servers, a system's result consumer now
  lives until the server stops (#632): webhook, schedule and correlation wakes
  after every agent has ended are consumed and tracked like wakes while agents
  were running. A woken agent's terminal error (budget, retry limit, inbox
  overflow, `proc.exit`, fatal state) stops the system and is reported on
  stderr while the server stays up; an ordinary woken error is logged and the
  server continues. `forge run` still ends when its agents end.
- `forge cost` and `forge run --dry-run` now plan skill calls (#892): a
  capability with a deterministic executor is a zero-token `skill` effect, and
  any other skill call is a `skill` operation estimated as one request from
  the skill's instructions (500 tokens if it is not loaded) plus its
  arguments, a lower bound because the model may take more tool turns. A skill call in a
  loop is multiplied like `reason`, and both commands use the skills their
  check already loaded. Programs without skills keep the same output.
- `forge cost` and `forge run --dry-run` now count model calls and effects in
  handler `requires` conditions, `on fail: give` expressions, agent
  `if stuck` bodies and `subscribe ... where` filters, with locations naming
  the place (`... requires`, `... requires on fail`, `... .if stuck`,
  `... .subscribe <event> where`); nested expressions inside model calls,
  `exec`, `command`, sessions and `find` are walked too (#883).
- A handler may consist of `requires` clauses only (#881): if every guard
  holds it ends without a value, like a handler whose last statement gives
  nothing. A handler with no body at all stays a parse error.
- Tasks run their `if fails` block when the task body returns a catchable
  error (#875); the block sees only the task's parameters (a body-bound name
  is `E168`) and its `give` is checked against `gives` (`E171`). Control
  signals, budget exhaustion, inbox overflow and stopped-run or closed-stage
  refusals are not caught. **Breaking:** a body-bound name is no longer
  visible in `if fails`, and `retire` is no longer caught by `try ... or`.
- `learn` keeps the confidence of what it stores (#849): `learn x` stores the confidence of `x` (a number or unknown); `learn from interaction(question, answer)` stores the confidence of `answer` (a third `Number` argument is stored as stated, limited to 0..1; any other value is a runtime type error); `learn from document` stays `1.0`.
  `knowledge.supersede` stores the confidence of `content`, and learning, importing or superseding with a text that another current entry already has keeps the more certain confidence (a number replaces unknown or lower; otherwise nothing changes).
  A text that only another project's entry has is stored for the own project; before, `learn` dropped it.
  `recall`, `knowledge.query` and `knowledge.list` are never more certain than the entries returned (`knowledge.open` gives the stored confidence): the result takes the lower of the match and the returned stored confidences, unknown wins over numbers unless a value is `0.0` (which wins), and an unknown result has source `Unknown`.
  A `knowledge.list` reference field shows stored confidence as a deterministic `Number` or unknown (`()`/JSON `null`).
  Spawn and import confidence caps leave unknown entries unknown (a `0.0` cap makes every entry `0.0`), and exporting above a confidence skips unknown entries.
  Known-confidence store and package JSON is unchanged and existing stores load unchanged; unknown confidence serializes as `null`, which older readers reject instead of reading as certain, and package `avg_confidence` counts unknown as `0.0`.
- Built servers behave like `forge serve` (#795): `[embeddings]` opens the
  vector index at `<storage root>/vectors.json` (provider failures warn);
  `content/` is read from the first source's folder and seeded as
  `page:<slug>` with the same slug order and file-name escaping; wake-webhook
  secrets are read where `forge wake rotate` writes them, also when a
  knowledge store is declared without `[storage] root`, while other runtime
  data keeps its store and a shared file is opened once. `--reset` removes
  both stores and `vectors.json` before the index opens. An older built
  server's runtime-store secrets are no longer read; run `forge wake rotate`
  again.
- Derived lists, records and text keep the lowest confidence of the values
  they used (#851): indexing caps the selected element or field by the index
  or key, indexed memory updates keep the index and item confidence and
  recompute the list, `winning_lines`, `join`, flow stage records, the whole
  event record, the whole `memory` record and the "tests passed" claim all
  keep what their inputs left.
  All-sure inputs give the same result as before, and `when x.sure` can now
  take the other branch for a doubtful derived value.
- The cost totals of a server (`/__forge/inspect/costs`) no longer miss model
  calls when many trace events arrive at once (#847). They are counted when
  they are traced, not read from the event stream, which drops events for slow
  readers as before.
- `forge send` and `forge agent` now use the `states` block named by the
  agent's `lifecycle:` instead of the file's first `states` block (#839). An
  agent without `lifecycle:` gets no states; generated agent programs no
  longer attach the first `states` block to an agent without `lifecycle:`.
  A state saved from the wrong block is not found in the right one.
- A running system no longer misses the terminal error of a warden while the
  agent registry is locked by someone else (#841, #844).
- A warden with idle agents no longer keeps a processor core busy (#841): it
  waits until an agent ends or a signal arrives.
- Opening or saving a knowledge store, storage or a session no longer fails on
  Windows with "Access is denied" when another thread or process creates the
  same directory at that moment (#837).
- Type constructor calls evaluate their arguments once (#832): calls in
  constructor arguments ran and were charged twice; they now run left to right
  once each, two arguments keep their left-to-right order, and nested
  constructors no longer double the work per level. Record shape, labels,
  positional names, `match` and confidence are unchanged.
- Pool strategies `fastest`, `majority`, `quorum` and `first` now name the
  first worker error (or `worker panicked: ...`) when they have no usable
  result, e.g. `pool 'workers': all workers failed: flow error:
  text.to_number: 'bad' is not a number` (#828). `quorum` keeps its plain
  `quorum of N not reached` text when workers disagree without failing;
  retiring workers add no reason, and cancelled tasks are ignored. Task
  workers of a pool now appear in the trace as `task_call` and `task_return`,
  like other task calls; error texts stay out of the trace.
- Startup under a low address-space limit (#833): when the forge thread or
  the tokio runtime cannot be created (e.g. under `ulimit -v`), `forge` and
  generated programs print a clear error and exit `1` instead of panicking or
  hanging; workers keep 64 MiB stacks with a >=2x measured margin.
- Deepest programs allowed by the existing limits no longer abort (#821): the
  CLI and generated binaries run on a 256 MiB stack with 64 MiB tokio worker
  stacks (`forge::run_on_big_stack`), so 64 nested parentheses with 256 postfix
  operators each, 400 `try ... or` steps and 300 nested `session ... budget`
  steps check and run instead of overflowing. Postfix operators may follow a
  parenthesized fan-out (`("a" | "b")[0]`), and a fan-out inside another stays
  nested (`((1 | 2) | 3)` is `[[1, 2], 3]`).
- Deep expressions and recursion no longer abort the process (#821). A chain of
  binary operators is evaluated, checked, resolved and costed iteratively
  (one stack frame per term, not one per operator), and `Expr` cloning and
  dropping are iterative. Source bracket nesting is capped at 64 with an
  `E001` diagnostic at the opening bracket. Evaluation grows the stack on
  demand, and active FORGE calls are capped at 500: going deeper is a catchable
  runtime error naming the function and its line/column, handled by wardens
  and `try ... or`; another request, agent handler or run starts at depth 0.
  Flow stages and pool task workers inherit the caller's depth, generated
  programs carry the same limit and source locations, and a deeply nested JSON
  request body gets HTTP `400` instead of crashing the server. Test threads no
  longer need `.cargo/config.toml`'s raised `RUST_MIN_STACK`.
- Long postfix chains no longer abort the process (#821): more than 256
  `.field`, `.method()` or `[index]` operators on one expression is an `E001`
  parse error, and `forge parse` prints a binary-operator chain flat instead
  of dumping it nested. A fan-out's first branch is again a postfix
  expression, so `(n + 1 | n)` is an `E001` at that branch ("fan-out branch
  with an operator needs parentheses"). A call-depth error in a multi-file
  program names its file and local line/column, including when an empty file
  sits between the others and when the call comes from a spawned, system or
  warded agent or a pool worker.
- `forge send` and `forge agent` now run the same single-file static check
  as `forge run` before storage is opened, a provider is asked or anything
  starts: errors print the usual diagnostics and end with exit code `1`
  (`<command> blocked: N error(s); nothing was executed`; `--json` reports
  the blocked-run envelope), while warnings are shown and do not block and
  only warning diagnostics appear in a `send` envelope's `warnings`
  (failed handlers and `proc.exit` envelopes included). The configuration
  is found as before (`FORGE_CONFIG`, `./forge.config.toml` or
  `~/.forge/config.toml`); a `forge.config.toml` beside the program is not
  used. Skills come from that configuration plus the `forge.project.toml`
  beside the program when present, loaded once for both the check and the
  executor; the agent can call the skills the check accepts — before, a
  skill call in `forge send`/`forge agent` failed at runtime with no skill
  executor. A missing skill folder declared by that manifest is reported
  in the `send` and `cost` JSON envelopes, with the previous `error:` text
  and exit code `1` in human mode. `forge cost` now runs the same static
  check and resolves skills from the configuration plus the
  `forge.project.toml` beside the program: errors exit `1`, warnings keep
  exit code `2`, and no provider is built. `forge run --dry-run` resolves
  configuration skills like `forge run`, without the beside-file manifest.
  Single-file execution and estimation commands share one check; `forge
  check` keeps its own path (#815).
- `proc.exit(code)` now ends `forge run`, a task, a spawned agent or a system
  agent with that code instead of an empty runtime error and exit code `1`
  (#747). It is uncatchable by `try ... or`, pool strategy/`fallback` and
  wardens (no failure signal, restart or escalation), stops running agents
  like budget exhaustion, keeps the output produced so far, and stops open
  sessions; background commands are stopped at the end of `forge run`, but
  `forge send` and `forge agent` do not stop them yet (#643). The first
  terminal result decides the exit code. With `--json` code `0` is a success
  envelope and a non-zero
  code is an error envelope naming `proc.exit(code)`, both exiting with the
  code. A serving request that calls `proc.exit` gets HTTP `500` naming
  `proc.exit` while the server stays up, and generated executables exit with
  the code.
- Wake blocks take effect only when a `system` binds the agent (#776): the
  `webhook-bot` template gains a `system` block that binds `triage_bot`, so both
  `POST /wake/triage_bot/inbound` and `POST /webhook/inbound` reach its handler
  while `fn main` stays the `forge run` entry point. `forge serve` and generated
  servers print one warning line per agent and block kind (`webhook`,
  `schedule`, `correlate`) without effect; a failed system runtime build
  keeps only its existing warning. The reference documents the rule.
- Session processes started by spawned agents, system agents, pool workers,
  warden-restarted agents and wake-created agents are now killed when the
  program ends, including on a run that ends with an error and when the top
  program itself never used a session. Every session manager created in the
  process registers in one list with weak references, and a manager created
  after the exit stop begins refuses new sessions (#803).
- A session's isolated worktree is now removed once both the session has ended
  and its expression, including hooks, is done. After a failed progress hook or
  a dropped expression the worktree goes when the session ends; it stays if the
  kill fails or the session is still live when the program ends (#753). In
  `forge run` and generated executables, not generated servers, resumed sessions
  now share the run owner created before resuming, so a run that ends after the
  budget is used up cancels a resumed session exactly once (#753).
- The uncertain checker now treats an element taken by index (`r[0]`, `r[0].id`)
  and a `for` loop binding over an uncertain iterable (name, field, index, or
  direct oracle call) as tainted, so they need a confidence dispatch before
  `give`. The loop variable is clean when the iterable is dispatched first, does
  not leak taint past the loop, and a shadowed outer name keeps its pre-loop
  state (#799).
- Servers built with `forge build` now share the `forge serve` wiring for
  `correlate` blocks, `webhook` triggers, the shared agent lifecycle,
  wake-secret storage, cost/task-history aggregators and server introspection
  hooks, so correlated events route and signed `/wake/{agent}/{trigger}`
  requests are accepted (#789).
- `forge build` now reads the generated executable path from Cargo's JSON
  message stream, so it works on Windows and with `CARGO_TARGET_DIR` or
  `CARGO_BUILD_TARGET`, and the copied output gets the platform executable
  suffix when it has no extension (#789).
- The instance registry no longer keeps every ended instance: whenever an
  instance is registered, ended entries beyond the 1000 most recently
  registered ones are dropped, so the registry of a long-running server whose
  handlers spawn children stays small. Running and stopping instances do not
  count and are never dropped, an alias taken over by a newer instance stays
  with it, and `find` and `retire` of an ended child behave as before while its
  entry is kept (#786).
- A `session` expression without `gives AgentResult` now returns the result's
  `plan` text, falling back to `patch_summary` and then to empty text for an
  `AgentResult` record, instead of the newline-joined text of every result
  field; other record and non-record values keep their old text, the confidence
  stays, and `gives AgentResult` is unchanged (#779).
- A handler that ends with `retire` now traces exactly one `HandlerCompleted`
  with status `success` after its state is saved; a failed save still traces
  `error` (#780).
- Ended child agents now report status `ended` in `find` and
  `/__forge/inspect/agents` instead of `running`, and no longer count toward
  `max_agents`, so a later wake or spawn is not refused after a child has
  finished. Their registry entries stay so `fn main` can read their result and
  `retire` by alias works as before (#778).
- Wakes are no longer lost when their target agent is ending or has ended
  (#768): an ended child is replaced with stored state, an ending instance is
  waited for up to 5 s, and a wake reaching no subscriber fails (webhook `503`
  with no `webhook_received`, correlated `emit` error). A `mode: wake` webhook
  implies the subscription on its `emit` event unless one is already declared
  (its `where` filter still applies; explicit `subscribe` delivers once), and a
  `correlate ... emit: E` publishes `E` after the inbound event for the woken
  agent; unread events dropped when an agent ends trace `agent ended`.
- A large session prompt no longer blocks the start (it is written in the
  background while the timeout already runs), a panicking output reader fails
  the session with `adapter '<name>': reading output failed`, and a run that
  ends through an exit (every `forge` command and generated program that runs a
  program, success or error, not Ctrl-C) stops its live agent processes and
  kills late-starting handles; stored session state stays as it was (`starting`
  or `running`), except a session with an accepted stop is stored `cancelled`
  unless its process could not be killed; worktrees stay, and a session that is
  still live keeps its worktree (#763).
- Session stops are ordered against completion, during start or resume (#763): first
  stop wins; own timeout or own budget fails its `session` expression with that error
  and no `on complete` (before: empty result and `on complete`); a final cost at the
  run budget or over the own budget ends `failed` with the budget error; `try ... or`
  catches own timeout/own budget, not the run budget; a valid result delivered and
  verified during grace ends `done`; kill failures stay live; failed attaches fail.
- Fatal state errors (`Storage`, `DuplicateAgentState`) now end the run in the
  remaining #615 paths: a warden signal race joins with the error and takes the
  terminal stop, warden startup and restart reject damaged state before
  subscribing or running `on start`, and detached children propagate them.
- A session adapter's process is owned by one task: a forced stop reaches the
  agent even after it closes stdout and stderr, and a signal-ended process fails
  with its signal number; stdout and stderr are read concurrently with a bounded
  post-exit drain (#763).
- A flow stage that outlives its wave (for example, held in a synchronous call
  past the drain limit) now starts no further statement and publishes nothing
  after the flow returns; a publish already begun is delivered once (#741).
- A flow stage held past its wave ends each held statement at the held
  expression: when the expression returns after the wave ended, the refusal
  replaces its result, so no `say` is printed, no `retire` is carried out,
  `learn`, `data.store` and persistent-memory writes do not happen, a `spawn`,
  `session` or pool call does not create, store, register or start work, and
  `try ... or` does not evaluate its fallback after a late-stage refusal; the
  gate check runs when expression evaluation returns and only inside a stage
  gate scope; a correlated `emit` can still wake its target before its refused
  publish (#777).
- Records and skill arguments render in field-name order instead of random
  `HashMap` order (#764): templates, `say`, prompts, persisted JSON and skill
  prompts (positional `_0`..`_10` numerically); type errors print values with
  `{}`; `_type` sorts before `_value`, single-field records print only the value.
- Concurrent wakes of a dormant stateful declaration take the live-state claim
  before restoring state, then register one instance and return its handle to
  every caller; a held claim fails with `DuplicateAgentState`. A correlated emit
  whose rehydrate hits storage or duplicate state returns the error unpublished (#615).
- E020 now keeps a copy of an uncertain name uncertain, counts a value as
  checked only if it was checked on every path, and treats `match` on
  `.success` / `.exit_code` of a `command` as a gate (#621).
- A `pure` function now rejects non-pure built-in capabilities (#759): every
  capability registered in `CapabilityRegistry::builtin` except
  `text.to_number`, `text.replace`, `toml.parse` and `json.parse` fails
  `forge check` with `E034` naming it. Calls to flows and pools (`p(x)`,
  `p.send(...)`) are refused with `E033` like tasks, including nested positions.
- A `pure` function now rejects every side-effecting statement, not just LLM
  operations (#593): `emit`, `forward`, memory updates, `transition to`,
  `start`/`cancel`/`reset` timer and `retire` fail `forge check` with the new
  `E034` ("pure function performs a side effect"), which names the statement
  and points at moving side effects to a `task`. `learn`, `spawn` (`E030`) and
  `escalate` (`E032`) keep their codes. `check_pure_stmt` matches every
  statement kind explicitly, and `when` clauses and nested `if`/`for`/`match`
  bodies go through the same check. `docs/forge-reference.md` lists the
  allowed and forbidden operations.
- `forge check` now rejects a system that binds the same agent more than once
  when a warden manages that agent (#739). A warden supervises one instance
  per name, so all but one instance would have started unsupervised; the new
  `E093` error, reported at the second binding, names the agent, all its
  bindings and the warden, and suggests binding it once or declaring a second
  agent. Two bindings of an unmanaged agent, and one binding per system, are
  unchanged.
- A pool worker (agent or task) that ends with `retire` now gives no answer:
  `all` records `Unit` and continues, while `fastest`, `first`, `majority` and
  `quorum` leave it out and run their fallback or fail with the pool error
  instead of ending the caller silently (#751).
- A handler that ends with `retire` is a normal end in `forge send`, the
  `forge agent` REPL and generated agent binaries (#618): no
  `error: retire signal (internal)` line and exit 0 (`forge send --json` emits
  a success envelope with `result: null`), and the REPL stops instead of
  dispatching the next event.
- Provider health checks no longer send a paid completion (#617). A generated
  server now asks OpenAI-compatible and Anthropic providers for their model
  list. A server without that route (`404`, `405`) counts as reachable; other
  errors do not. The check no longer proves that the configured model answers.
  The API key is removed from provider error messages.
- A warden-supervised agent with no live instance is no longer recreated
  outside its warden (#692): `AgentLifecycle::rehydrate_or_spawn` returns
  `AgentLifecycleError::Supervised` (`agent '<name>' is supervised by a warden
  and has no running instance; it cannot be woken outside its warden.`) for a
  supervised declaration, whether called by binding alias or declaration name,
  while a live supervised instance is still reused; `mode: wake` schedules,
  correlation routing and webhooks report the refusal instead of spawning an
  unsupervised attempt, with wake and correlation refusals also printed to
  stderr and the refusal recorded as the schedule's error.
- A `FORGE_CONFIG` file that is missing, unreadable or invalid is now an error
  everywhere (#625). Built binaries no longer continue with a discovered or the
  embedded configuration, and `cost`, `store recover`, `wake` and
  `run --dry-run` no longer continue with a warning and the mock configuration.
  The error names the path. Nothing changes when `FORGE_CONFIG` is not set, or
  when mock is selected with `FORGE_MOCK=1` or `FORGE_PROVIDER=mock`.
  `forge serve` reports the same error with the path instead of exiting
  silently. A generated server binary's `install-service --config` validates
  the file and stores its canonical path before creating the log directory or
  service unit.
- A failed or timed-out supervised recovery is classified as `Stuck`, not
  `Crash`, and sends no signal (#692).
- A clean agent exit waits for the agent's queued signals before it is handled,
  so a supervised recovery's `Stuck` still acts when an agent without
  subscriptions finishes right after recovering; an error exit is handled at
  once and its signals are stale (#692).
- The warden no longer acts on a released name: wrapped signals are dropped as
  stale, exits and scopes ignore it, snapshot and supervision-tree lists name
  only managed agents, and adopting a released name supervises it again; budget
  errors still stop the run (#692).
- Spawning all agents twice keeps one instance per name, and stopping agents
  without a system owner aborts every named agent before waiting for cleanup
  locks (#692).
- A session started by an agent carries the owning instance as its
  warden-signal origin even without tracing (#692).
- A background `command` now publishes its terminal status (`completed`,
  `cancelled`, or `timed_out`) only after its output readers have drained
  within the 200 ms bound and stopped, so polling `command.status(handle)`
  until it leaves `running` and then reading `command.output(handle)` once
  returns the whole tail, including a trailing partial line without a newline.
  A natural exit uses the same bound: readers stop even when a grandchild keeps
  the pipes open, and what that grandchild writes later is not captured
  (#661, #665).
- A `data.search` cancelled while waiting for the vector-index lock after the
  paid embedding provider returned is now accounted exactly once (#686): its
  `llm_response` is traced with confidence `0.0` and its tokens and cost are
  recorded in the run totals; a call that crosses the budget traces
  `llm_response` before `budget_exceeded` and leaves later paid calls refused.
  A completed search still settles once with the best score as confidence.
- A failed vector-index write or a damaged index file is now an error (#708):
  `data.embed` reports a failed write as a storage error naming the index path
  and rolls back the in-memory change (including an upsert of an existing id),
  non-finite embeddings are refused before any change, the paid embedding call
  is still accounted, writes go through a temporary file and rename so the
  existing index survives, and a symlinked index file keeps its link. A
  damaged, unreadable or dangling index file fails
  `VectorIndex::new` with a storage error naming the path, leaves the file
  untouched, and makes `forge serve` exit non-zero before storing or seeding
  content and before listening.
- Knowledge transferred by a filtered `spawn child ... with knowledge where`
  now takes the child store's `project_id` (#727): a scoped child receives its
  transferred entries tagged with its own scope and recalls them, an unscoped
  child receives unscoped entries, and the parent's store file is unchanged.
- `KnowledgeStore::merge_imported` now deduplicates by content and `project_id`
  and records each entry stored during the same call (#717): duplicate content
  in one package is stored once, content held only under another `project_id`
  no longer blocks an import, and entries keep the `project_id` they arrive
  with.
- Agents that declare the same knowledge store now share one live instance
  (#716): entries both agents learn are all persisted and each agent recalls
  the other's entries instead of the last save erasing them.
- A spawned child that declares its own knowledge store now opens and writes
  that store instead of the parent's (#711); a child declaring the parent's
  store shares the parent's live instance.
- `forge import` now scopes imported entries to the target the operator chooses
  (#714): `--project-id <id>` opens the scoped store `<into>/<id>/` and tags
  every imported entry with that id, while importing without the flag keeps the
  target unscoped with `project_id: null`. Imported entries no longer keep the
  package's `project_id`; the source agent stays recorded in each entry's
  source, and `merge_imported` still preserves the original tag for #359. The
  `--json` envelope adds `project_id`, and the success line names the scope
  when one is given. `/` is the only separator for `--project-id`: empty, `.`
  and `..` components and any `\`, `:`, `{`, `}`, `"`, whitespace or control
  character are rejected before anything is read or written. Import never
  evicts existing entries from the target store, even at the default
  10,000-entry cap.
- `forge export` now opens the same scoped knowledge store the agent uses
  (#710): a literal `project_id` is honored so entries come from
  `{store}/<project_id>/knowledge.json`, non-literal project ids and templated
  store paths resolve the same way they do at run time, and export stays
  read-only without applying the agent's `max_entries` or `retention`.
- A damaged knowledge store file is now an error instead of an empty store
  (#707): a `knowledge.json` that exists but cannot be read or parsed
  (including a zero-byte file, a directory in its place, or a dangling
  symlink) fails startup naming the file path and cause, leaves the file
  untouched, and exits non-zero for `forge run`, `send`, `export`, `import`
  and the store `forge serve` opens at startup; a missing file is still an
  empty store.
- A failed knowledge store write is now an error instead of silent data loss
  (#589): `learn` and `forge import` report the store path and OS error and exit
  non-zero, a failed learn does not poison a retry, and `recall` still returns
  text from a read-only store while printing one warning per store instance.
  Writes go through a temporary file and rename, so a failed write leaves the
  existing store intact, and a failed write in a `system` stops the run.
- `forge test` replays a recording whose calls all name the mock provider with
  no provider configuration at all, with or without `--expect`: the fixture
  alone selects the mock provider, so a replay no longer needs `FORGE_MOCK=1`
  or a mock config. A recording that names any other provider still requires
  that provider to be configured, and a missing, malformed or exhausted
  recording stays a fixture error with exit 1 and no provider request (#606).
- `recall` now enforces its 2,000-estimated-token target for the first hit too (#604): an entry that does not fit the remaining budget is skipped whole (never clipped) so later, smaller entries may still be returned, the separator joining entries counts toward the budget, and a recall where nothing fits returns the empty result. Access metadata is updated only for entries actually returned.
- Trace frames reserve the root `event` and `ts_ms` fields for the trace kind
  and timestamp; payload application event names are now written as
  `event_name` in `pool_send`, `event_emit`, `event_delivered` and
  `event_delivery_failed`, so a delivery failure for `Item` serializes as
  `"event":"event_delivery_failed","event_name":"Item"` (#607).
- A pool now waits (bounded to 3 seconds) for its aborted workers to stop
  before returning, so foreground commands run by losing workers are killed
  and reaped before a successful run exits (#664).
- Pool worker descendants are tracked by the run (#631): task workers, agent
  workers and the pool fallback share the run's registry and owner, a child's
  terminal error fails the run, an outer terminal error stops the child, and a
  refused pool call runs neither a worker nor its fallback.
- Agent resources are cleaned up on every exit path, including abort before
  first poll, abort mid-handler and panic (#590): timers and background
  commands are cancelled, a worktree is removed before the stop returns when
  removal finishes inside the deadline (otherwise it is reported outstanding),
  and exactly one `AgentShutdown` is traced for an armed agent.
- A terminal error now reaches all work a run started — agents, detached
  children, wake-created agents, pool workers, flow stages, timers and
  commands — within the single deadline, and late wakes publish nothing (part
  of #613). Stopping one run no longer sweeps a registry shared with another
  run. A background `command` still running when `fn
  main` completes is ended with the run; a successful run waits for its cleanup
  (worktree removal, command reaping) before returning, and stop warnings count
  outstanding tasks and still-owned instances. Any error raised by the `fn
  main` body itself stops everything the run started — the body's error wins
  over a detached child's. Normal completion stops nothing but bounds that
  cleanup wait the same way, warning with the count still running; a stop tells
  the wake service to stop at the seal, and a warden handles no signal queued
  before it (#655). A warden's terminal stop aborts every agent it manages, not
  only the ones the run owner tracks, so an agent spawned before the owner was
  attached cannot outlive it.
- A `fn main` run now owns an instance registry, so a budget or retry-limit
  error raised by a descendant spawned from an agent handler fails the run
  instead of being dropped, and a successful run waits for every detached
  descendant (with or without a budget) so its output and charge are in the
  record when `forge run` reports (#623). A terminal error aborts the tracked
  descendants and awaits them; a child is spawned and tracked under one
  registry write lock, so a parent cancelled at the handoff cannot orphan it.
- A terminal budget or retry-limit error from an agent re-created by a wake
  now stops the system (#624): wake-created agents are tracked in the shared
  instance registry's detached list and the system monitor is their consumer,
  so a crossing wake-created call fails `forge run` with the typed budget
  error and stops remaining work. The spawned task unregisters its own
  instance id after dropping the process, so the next wake creates a fresh
  instance, and on a terminal error it terminates the lifecycle before
  unregistering so later wakes are rejected. When the system finishes
  normally, the monitor closes detached tracking under the registry write
  lock: a wake handed off before the close is consumed by the monitor, one
  handed off after is not retained or aborted, and repeated later wakes no
  longer grow the registry's retained handles. A wake after a terminal
  failure is rejected; ordinary wake failures still allow the next wake.
- The engineering-team proof command uses a portable Python millisecond clock
  instead of GNU `date +%s%3N`, so GNU and BSD `date` both work; each pass
  records the names of the checks it ran and the script fails when any required
  check is missing, and `--self-test` reruns the proof with stub `1003N` and
  BSD-mimic `date` commands (#609, #574).
- Review fixes for #602: system monitoring now always reads detached children
  from the shared instance registry, so a system built with
  `with_shared_infrastructure` propagates a detached child's terminal budget or
  retry-limit error instead of dropping it; `data.search` traces and records an
  embedding response before rejecting an empty result, so a crossing charge
  fails with the budget error and the tracker total includes it; LLM admission
  returns early without a configured limit, and the redundant pre-dispatch
  `ensure_*` checks for LLM calls are removed while the embedding pre-check is
  kept. The reference, proof limits and roadmap record the pool-timeout
  accounting limit and follow-ups #623, #624 and #625.
- Budget errors now propagate through pools and detached children (#602):
  a pool worker that crosses the run budget ends the pool call with the typed
  `budget_exceeded` error instead of being treated as a failed answer,
  outvoted by successful siblings, or converted to a fallback by `try ... or`
  or the pool `fallback` task. Exhausted trackers refuse pool and fallback
  dispatch before any worker runs; under a zero limit free pool workers still
  run and paid calls are refused per provider. Pool worker executors share the
  run's tracker; with a budget configured, a pool call returns after all its
  workers have finished or the pool's timeout expires, so every worker that
  finishes before the pool's timeout is counted and a budget error is
  seen before the result is used; a worker cancelled at the timeout may still
  be charged by the provider without being counted, and the pool call can
  still succeed with the winner's answer, while without a budget remaining
  workers are aborted as before. A detached child's terminal budget or
  retry-limit error
  now fails the run and stops remaining system work (exit 1 under `forge
  run`; the system stops while HTTP stays up under `forge serve`), preserving
  the first terminal error even after the finished handle is pruned by a
  later spawn. Ordinary detached child errors stay discarded; `Storage` and
  `DuplicateAgentState` errors are terminal (#615).
- The engineering-team proof now asserts the fixed behaviour for the closed
  adoption blockers (#609): the three gate-bypass fixtures are expected `E150`
  check errors and blocked runs, `retry-cap` runs in both passes and asserts
  exit 1 with one Restart, one terminal Escalate and the retry-limit error in
  under 5 seconds, `resume` asserts terminal-state restore plus `forge run`
  restore with storage and fresh runs without it, `task-board` asserts board
  state survives a second `forge run` process, and `budget` asserts exit 1 with
  one call, the budget error envelope and one `budget_exceeded`/Budget Escalate
  trace event, then exit 0 with all six calls under the plain mock config. The
  example validation harness accepts an optional `run_error` expectation on a
  mock-run case, and `scripts/proof-engineering-team.sh` prints
  `PROOF OK (99 checks, 2 passes)`. `docs/proofs/574-engineering-team.md` moves
  the closed gaps to supported rows and updates the adoption guidance.
- `[llm.budget].max_cost_usd` now stops a run (#602): `forge run`, `forge
  send`, `forge test`, `forge trace`, `forge serve`, `forge agent` and built
  binaries build one shared cost tracker from the config (after the
  `FORGE_BUDGET` override) across agents, tasks, pools, skills, embeddings,
  warden restarts and wake-created agents. Generated binaries resolve the disk
  config first, else the embedded config, apply environment overrides once,
  and fail at startup on invalid config rather than falling back to mock.
  Admission is checked before every provider attempt, including fallback
  chains, and only when the call's resolved providers can charge.
  `forge test` replay reports zero cost. After a response its `llm_response`
  trace is emitted and usage recorded, then a record that reaches or crosses
  the limit fails with `budget exceeded: spent $X of $Y` and follows with the
  `budget_exceeded` trace. An exhausted tracker refuses later paid calls
  before dispatch, and exhaustion latches. A zero limit refuses paid calls
  from the start while zero-cost calls (including a free mock embedding) never
  exhaust. Limits and `cost_per_1k_*` prices must be finite and non-negative
  at config load; non-finite or negative reported charges fail closed with a
  budget configured. Budget admission and accounting are separate steps:
  calls already admitted when the limit is reached are charged. Without a
  warden the run ends with the runtime-error envelope and exit 1; with a
  warden the failure is classified once as `budget`, always escalates
  terminally, and returns the budget error. `try ... or` and provider fallback
  re-raise the error; skill budget failures use a typed error. The tracker
  accumulates sub-microdollar charges instead of truncating each call, formats
  tiny amounts distinguishably, warns once per tracker, and emits one
  `budget_exceeded` trace event. `max_total_tokens` remains unenforced.
  Session costs count against the shared limit and provider health checks spend
  nothing. See #617.
- `forge run` now resumes stored agent state when storage is opted into
  (#601): a non-empty `FORGE_STORAGE_ROOT` or a configured `[storage] root`
  opens the shared store and restores agent memory and lifecycle state by
  declaration name; memory and lifecycle are checkpointed at handler
  completion and on retirement, so a later run continues where the previous
  one stopped. Without storage, runs stay fresh and a `memory persistent`
  agent prints one warning per run. With storage enabled, `forge run` validates
  stored state when the system starts and at each handler checkpoint; a corrupt
  value or a second live instance of a stateful declaration found there fails
  the run with an error naming the key. Storage errors on warden signal-race,
  startup and restart paths, and failures of detached children or of
  wake-created agent tasks fail the run; failures of stored memory and
  lifecycle state are also traced as `storage_error` (a failing `learn` fails
  the run without that trace event). A pool call returns such an error instead
  of using another worker's answer or the fallback. A wake refused before the
  agent starts is reported to its caller (webhook 500, schedule failed,
  correlated `emit` returns the error) (#615). Not restored: instruction
  position, inbox contents, timers and schedule lease state.
- The command gate (E150) now follows a command result to every use (#577):
  copying a result's output into a variable, passing it to a task or function,
  interpolating it into a template, putting it in a collection or constructor,
  or reusing a result from an earlier loop iteration no longer bypasses the
  check. A result is cleared only by branching on `.success` or `.exit_code` of
  the name assigned directly to the command result, using `if x.success` /
  `if not x.success` (also parenthesised), `x.success == <bool>`,
  `x.exit_code == <number>` or `!= <number>` in either operand order,
  `match x.success` / `match x.exit_code`, confidence dispatch
  (`when x.sure` / `.unsure` / `.unreliable` / `.conflicted`) for a direct
  `command` or `exec` assignment, and the pipe forms `x >> _pipe.success` /
  `x >> _pipe.exit_code` with the same wrappers. Boolean combinations,
  `try`/`or`, templates, calls, aliases of the whole command record, names that
  may hold several results, and `requires` conditions never clear a result.
  `give` ends a path, branches join conservatively, and `match` has a no-match
  path unless covered. A result produced inside a loop must be checked in the
  iteration that produces it; a result carried from an earlier iteration stays
  unchecked. Diagnostics name the command's line and column and the bound
  variable when present, and never suggest `.success` on a name that is not
  the direct binding. Parenthesised `command` / `exec`, endpoints and
  `if stuck` bodies are checked too; `say` of an unchecked value stays allowed.
- `max_retries ... then escalate` now terminates instead of probing the
  circuit forever (#579): the failure that reaches the rolling-window threshold
  traces one terminal `Escalate` and returns `RuntimeError::RetryLimitExceeded`
  from the warded runtime and from the system run. `forge run` exits 1 with the
  runtime-error envelope preserving earlier output and the usage summary; under
  `serve` the agent system terminates with its tripped supervision snapshot
  kept and the server stays up. When the cap trips the system stops its wardens
  and agents on a best-effort basis; agents created by a wake or spawned from a
  handler may still be running until the process exits. Complete cancellation
  is tracked in #613. A wake for an agent of the terminated system is rejected.
  Automatic half-open probe recovery is removed; the `after N: escalate` ladder
  is unchanged.
- A terminal lifecycle state now survives restore (#578): destination-only states
  are part of the state graph with no outgoing edges, so `set_current` accepts
  them while unknown states stay rejected and every transition out of a terminal
  state remains illegal.
- Events from one emitter could reach a subscriber out of order (#575): every
  `subscribe` got its own bus channel and its own forwarder task, so the merge
  order across event names was a scheduling race. An agent now registers one
  inbox channel with the bus — declared subscriptions, schedules and correlates
  all deliver into it in the order one publisher emitted them, so concurrent
  publishes from different agents may still interleave differently between runs
  — and `where` filters still apply, with an event declared twice handled once
  if any filter accepts it.
- A subscribed agent that retired hung the system and dropped an `emit` made in
  the same handler (#576): `run()` joined forwarder tasks whose senders the bus
  never dropped, and the retire path skipped the event-sink drain. A retiring
  agent now publishes its pending emits, drops its inbox and is forgotten by
  the bus, so `AgentShutdown` is traced and a system whose agents have all
  retired exits; a warden restart re-subscribes cleanly, leaving no stale
  subscriber and no `subscriber disconnected` delivery failures behind.
- A system's agents wrote into private buffers instead of the run record
  (#550): `TaskExecutor::run` never handed `SystemRuntime` the shared `say`
  buffer, stdout echo flag or cost tracker, so for a program whose work happens
  in a `system` the `--json` envelope had `data.output: []` (and the lines
  leaked to stdout instead), system agent LLM spend was missing from `cost` and
  `data.summary`, and `forge run` warned `program completed without any
  observable output`. A system now inherits all three, supervised and
  unsupervised agents alike, including warden restarts; `serve` and other
  callers that never call the new builder keep their previous behaviour.
- A system subscribes every agent before any `on start` runs (#545): `run()`
  waits on a start gate that `System::start` opens once all supervised and
  unsupervised agents are spawned, so an `on start` emit reaches a subscriber
  bound later in the `system` instead of racing it to zero subscribers.
- A `system` exited while agents spawned at runtime were still running (#546):
  a `spawn` from inside an agent handler is fire-and-forget, and the run waited
  only for the agents bound in the system, so a child was torn down mid-call —
  its `say` never happened and its LLM calls were missing from the run summary.
  Detached spawns are recorded in the shared `InstanceRegistry` (which the
  children inherit, so descendants are covered) and `System::start` now waits
  for them.
- `forge run` (and `trace`, `test`, `run --manifest`) blocked on warnings, so a
  W080-only program exited 1 and human mode never said the run had been blocked
  (#547). Only errors block now: warnings are printed in human mode and listed
  in the envelope's `warnings` in JSON mode, the run proceeds and exits with its
  own code, and a human-mode blocked run ends with
  `run blocked: N error(s); nothing was executed`.
- A manifest or multi-file project is now checked as one composed program
  (#516): `check --manifest`, `run --manifest`, `forge build` and
  `check --merge` run the checker once on the merged program, so a lifecycle
  declared in `a.forge` and used in `b.forge` resolves instead of failing with
  a false `E040` — and every diagnostic names the source file its span belongs
  to, with that file's line and column (#519), instead of attributing merged
  spans to the first source.
- `with knowledge where category == <expr>` used to drop variables and
  interpolation, so the filter was empty. It is now evaluated at spawn (#538).
- `run --dry-run --json` and `forge cost --json` reported the plan estimate in the
  envelope's `cost`, which is the USD **spent** by the command (#528). Both
  execute nothing, so `cost` is now `0.0`; the estimate stays in
  `data.estimated_cost_usd`.
- `forge --help` printed `Usage: forge.exe …` on Windows, where clap takes the
  program name from `argv[0]`, while our own `forge help` printed `forge`
  (#476). The binary name is now pinned (`bin_name = "forge"`), so both paths
  print the same usage line on every platform.
- Diagnostic text output pointed at the wrong line/column after non-ASCII
  characters (#513): `src/diagnostic.rs` built ariadne with the default
  `IndexType::Char`, but every FORGE span is a byte range (pest offsets), so a
  `─`, `é` or emoji earlier in the file shifted every rendered caret, or dropped
  the snippet entirely. Text output's line and column are now correct after
  multi-byte text, and the column counts characters (`cli_output::line_col` keeps
  counting bytes for JSON). A span that is not on a character boundary (which
  `forge build` can produce for a merged multi-file program) is now clamped
  instead of panicking ariadne.
- The JSON envelope's `duration_ms` was ~0 for every command (#479): the clock
  started lazily inside `emit`, so it measured the time from `emit` to itself.
  It now starts as the first statement of `main` and reports the command's
  wall-clock time (a run whose `command` sleeps 200 ms reports ≥ 200 ms).
- `forge test --expect` line endings (#481): the output comparison ignored
  trailing whitespace but not the line ending, so an LF `expected.txt`
  committed to a repo never matched CRLF stdout on Windows (and a
  Windows-recorded expectation never matched on Linux). Both sides are now
  compared with `\r\n` normalised to `\n`.
- Pool workers, spawned agents and `forge send` now obey the JSON envelope the
  same way `fn main` does (#475): a pool worker's or handler's `say` lands in
  `data.output` instead of stdout (which broke the one-document contract), their
  LLM spend is in `cost` instead of missing or `null`, and `forge send` reports
  a measured cost (`0.0` for a deterministic handler) rather than an unknown one.
- Usage errors exit `1` in both modes instead of clap's `2` (#475), so exit `2`
  means "warnings only" and nothing else. In JSON mode a bad command line
  (`--json` in argv or `FORGE_OUTPUT=json`) prints one
  `{"status":"error","error":{"type":"usage", ...}}` envelope on stdout with a
  `run forge <cmd> --help` suggestion; `--help`/`--version` still exit `0`.
- `forge check --json` reports `line`/`col` as `null` for a diagnostic whose
  file was not among the parsed sources, instead of a fabricated `1:1` (#475).
- CLI stack overflow on Windows: the executor polls a program's whole future
  tree on the calling thread, and Windows sizes the main thread's stack at
  1 MiB, so `forge run` / `forge test` aborted with "thread 'main' has
  overflowed its stack" on any deeper program (flows, pools, agents). The CLI
  now runs on a thread with an 8 MiB stack (`MAIN_STACK_BYTES`, matching CI's
  `RUST_MIN_STACK`); `ulimit -s 1024` reproduces and verifies the fix on Linux.
  Found by the benchmark corpus, which is the first test to run `forge test` as
  a child process on Windows.
- Diagnostic rendering (#474): reports name the real source file instead of
  `<unknown>` (the ariadne source id was a bare span), and colour is emitted
  only when stderr is an interactive terminal, so piped or redirected output
  is plain text; `NO_COLOR` disables colour on a terminal.
- Clippy `double_must_use` errors on stable 1.99 from `async-trait` expansion;
  bumped `async-trait` in `Cargo.lock` (#489).
- RUSTSEC-2026-0285: bumped `rustls` to 0.23.45 in `Cargo.lock` (#472).
- Background `command.status()` / `command.output()` (#507): confidence now
  follows the process outcome at both record and field level — 0.9 when the
  process completed successfully, 0.3 when it failed, was cancelled or timed
  out, and 0.5 while it is still running. A `when h.sure` guard on a failed,
  cancelled or timed-out background result no longer takes the success branch.
- Invalid `[llm.routing]` values (#509): a value that is neither a provider
  name nor a list of provider names — `plan = 7`, `plan = { a = 1 }`,
  `plan = [1, 2]` — now reports `[llm.routing] phase 'plan' must be a provider
  name or a list of provider names (got integer)` instead of serde's
  `data did not match any variant of untagged enum RouteSpec`, which leaked an
  internal type name and never named the phase. Validation also walks phases in
  sorted order and reports every bad phase in one error, so the message no
  longer depends on `HashMap` iteration order. Phases that parse but cannot
  serve (empty chain, unknown provider) now render as
  `invalid [llm] configuration: …` via `ProviderError::InvalidConfig` instead
  of claiming a provider is unavailable, and the CLI types both cases as
  `error.type: "config"` in the `--json` envelope.

### Security
- RUSTSEC-2024-0449 (#524): replaced the deprecated `serde_yaml` with the
  safe-Rust `serde-saphyr` (deserialize only) for `SKILL.md` frontmatter
  parsing, removing the unmaintained `unsafe-libyaml` from the dependency
  tree. Frontmatter parsing errors keep the `invalid SKILL.md frontmatter:`
  prefix, and serde-saphyr's default budgets (max depth 64, 1,000,000
  nodes/events) turn deeply nested or self-referencing input into errors
  instead of unbounded recursion.
- RUSTSEC-2026-0346, RUSTSEC-2026-0347, RUSTSEC-2026-0348, RUSTSEC-2026-0349,
  RUSTSEC-2026-0381, RUSTSEC-2026-0382, RUSTSEC-2026-0385, RUSTSEC-2026-0386,
  RUSTSEC-2026-0486, RUSTSEC-2026-0538, RUSTSEC-2026-0592, RUSTSEC-2026-0649,
  RUSTSEC-2026-0650 and RUSTSEC-2026-0659: refreshed `Cargo.lock` to patched
  versions of `rustls` (0.23.49), `rustls-webpki` (0.103.17), `webpki-roots`
  (1.0.12), `ctutils` (0.4.9), `quinn-udp` (0.5.16), `serde_json` (1.0.157),
  `url` (2.5.9), `tokio` (1.54.2) and `rustix` (1.1.6), and replaced yanked
  `serde`, `serde_core` and `serde_derive` (1.0.230) and `pin-project-lite`
  (0.2.19) (#559–#569, #571–#573). The unmaintained warning for `chrono`
  (RUSTSEC-2026-0543) remains.
- RUSTSEC-2026-0338, RUSTSEC-2026-0339, RUSTSEC-2026-0340, RUSTSEC-2026-0341
  and RUSTSEC-2026-0342: bumped `quinn-proto` to 0.11.19 in `Cargo.lock`.

## [0.2.0] - 2026-08-31

### Fixed
- Release hardening (2026-08-27 merges): built-in capability namespaces in the
  boundary checker — `file.read` works inside agent `on start` handlers (#439
  / #435); `FORGE_HANDLER_TIMEOUT_SECS` env override for the agent-handler
  timeout, default 60s unchanged for compatibility (#443 / #442); stable
  clippy lint fixes in the runtime (#441 / #440); clone-dev Gate 3 resolves
  Slack routing before posting merge approvals (#433 / #430); Security Audit
  workflow gains `issues: write` and bumps 4 vulnerable lockfile crates
  (#445 / #444). Agent-handler timeout failures no longer surface as
  "not yet implemented" (`RuntimeError::Unsupported`); executor error
  plumbing was fixed alongside (#440).

### Changed
- Slack approval cards now split long approval bodies into multiple Block Kit
  sections, cap oversized cards before Slack's block limit, and include the
  exact Slack API response plus a compact block-payload summary when
  `slack.send_approval` fails. This fixes Gate 2 / Gate 3 `invalid_blocks`
  failures for quote-heavy clone-dev approval bodies (#428).
- Reset the clone-dev playground proof-run guidance around `ncmlabs/forge-playground`
  as a TypeScript proof-run tracker instead of the earlier Rust/Go scaffolds.
  The preflight now verifies the Node app, the repo-local clone-dev config owns
  the TypeScript `test_cmd`, and `#372` is documented as waiting for the clean
  app-specific queue prepared by `#409`.
- Completed the clone-dev proof run against `ncmlabs/forge-playground` for
  issue #372. The recorded run merged playground PR #36 from issue #26 with two
  human approval asks, first-try CI, one review round, and mastery advancing
  from novice to expert. Evidence is recorded under
  `metrics/proof-runs/2026-05-19-run4/`.

### Added
- Gate-3 (merge-PR) config toggle on the dev-cycle reviewer agent (T10.3, #369). Unlike gates 1 and 2, gate_three is not a standalone agent — the merge-PR approval flow already lived inside the reviewer in `workflows/dev-cycle/agents.forge`, so this PR adds a `[gates] merge_pr` boolean (with per-repo override via `[repos."<owner>/<name>"] merge_pr = ...`) plus a missing timeout state machine. **`merge_pr = true` (default):** existing `PostApproval` → `ApprovalResponse` → `skill.github.merge_pr` flow runs unchanged. **`merge_pr = false`:** reviewer auto-merges after the existing knowledge-store consultation (T2.2 still runs), skipping the Slack approval card and posting a `:robot_face: AUTO-MERGED` `PostMessage` confirmation instead. The `auto_reject` early-return preserves knowledge-store rejections on both paths. **Per-repo override** lets sandbox repos opt into auto-merge while production repos keep the gate, both resolved through the same `repo_config_for(...).merge_pr` lookup the reviewer already used for `auto_approve`. **Timeout state machine:** new `timer merge_approval_timeout: 300s` ticks every 5 min while the reviewer is in `awaiting_approval`; at elapsed ≥ 1× `gates.merge_pr_timeout_mins` the reviewer posts a single reminder via `PostMessage`, and at ≥ 2× it emits `WardenEscalation(cause: "merge_approval_2x_timeout")` plus a `:hourglass:` notice and transitions to idle. Cancelled on `ApprovalResponse`. Defaults: `merge_pr = true`, `merge_pr_timeout_mins = 30` — operators must opt out, never the other way around. Surface lives in `src/runtime/clone_dev_config.rs` (`GatesSection.merge_pr`/`merge_pr_timeout_mins`, `RepoOverride.merge_pr`, `CloneDevConfig.gates_merge_pr`/`gates_merge_pr_timeout_mins`, `ResolvedRepo.merge_pr`), `workflows/clone-dev/shared/types.forge` (`RepoConfig.merge_pr`, `CloneDevConfig.gates_merge_pr*`, extended `repo_config_for` fallback), `workflows/dev-cycle/agents.forge` (new `if repo_cfg.merge_pr == false` branch in the reviewer's `on AcceptanceMet` handler, new `on merge_approval_timeout.expired` handler with the 1x/2x cadence, `cancel merge_approval_timeout` added to `on ApprovalResponse`), and `workflows/dev-cycle/clone-dev.toml` (new `[gates]` keys with operator-facing comment). Tests: 5 new unit tests in `clone_dev_config.rs` covering default/authored/per-repo/symmetric-override/serialization paths, plus 6 new integration tests in `tests/clone_dev_gate_three_tests.rs` re-asserting the same surface at the loader-from-disk layer and adding a shipped-config drift guard. Live reviewer + GitHub-CLI behavior is deferred to a follow-up live smoke test mirroring `tests/clone_dev_gate_two_live_smoke.rs`. Carries forward the gate_one/gate_two reserved-keyword landmine: `WardenEscalation` invocation uses `cause` and `detail`, never `reason`.
- Gate-2 (start-implementation) approval flow for the clone-developer dev-cycle (T10.2, #368). New `workflows/dev-cycle/gate_two.forge` is the human-in-the-loop bridge between the planner (emits `PlanReady`) and the implementer (subscribes `ImplementationApproved`), mirroring the proven gate_one shape from T10.1 (#367) but keyed on `issue_id` (the dev-cycle correlation key) rather than Slack `thread_ts`. Pre-T10.2 the planner emitted `PlanApproved` and the implementer auto-started; gate_two sits between them so a human reviews each plan in Slack before any code is written. **Event rename:** `event PlanApproved` → `event PlanReady` in `workflows/dev-cycle/agents.forge:69-77` (the rename reflects "plan drafted, awaiting review" rather than the pre-T10.2 implicit auto-approval); the legacy `workflows/dev-cycle.forge` and the comment in `examples/agents/dev-cycle-lesson-smoke/main.forge` follow the same rename. The Observer cockpit's `REFRESH_HANDLERS` (`examples/observer/static/js/cockpit.js`) gains `PlanReady` / `ImplementationApproved` / `ImplementationRejected` so the pipeline view refreshes on the new transitions. **New events:** `ImplementationApproved(issue_id, repo, plan, criteria, branch, channel, callback_url, test_cmd, decision_by)` carries the same payload PlanApproved used to plus a new `decision_by: Text` field — the implementer's `subscribe PlanApproved` becomes `subscribe ImplementationApproved` and the handler signature gains `decision_by: Text` (consumed only as audit metadata; the implementer's flow is otherwise unchanged). `ImplementationRejected(issue_id, comment, decision_by)` is the terminal "no" path that flows back to the planner; `comment` is the rejection narrative and `decision_by` identifies who (or what — "system" on timeout) caused the rejection. **Reserved-keyword landmine carry-forward** (T10.1 surface contact): `ImplementationRejected.comment` is named `comment`, not `reason`, because `reason` is a hard FORGE keyword and declaring it as an event field silently mis-attributes to the next event. **Planner revise loop:** the planner now subscribes `ImplementationRejected where issue_id == memory.issue_id` and consumes the rejection comment as additional context for a fresh `reason "..." for plan` call, emits a new `PlanReady` with the revised plan, and is bounded by the new `[defaults] max_plan_revisions` (defaults to 3, per-repo override via `[repos."<slug>"] max_plan_revisions`). On exceeding the bound the planner emits `RequestHuman` and `escalate to lead` rather than emit yet another PlanReady. New planner memory carries `revision_count: Number`, `max_plan_revisions: Number`, and `title: Text` / `branch: Text` (needed to re-emit PlanReady on the revise path, since both are computed once during the initial `IssueAssigned` handler and stored). Helper-pattern landmine: the obvious `revised = reason ...; when revised.sure -> memory.plan_text = revised` shape errors at parse time because `memory_update_stmt` is not in `statement_inline` (same constraint that drove issue_creator's scaffold-event pattern in #365); the working shape is `memory.plan_text = revised` unconditionally followed by `when revised.sure -> say "..."` for the audit log. **gate_two structure** (180 lines, `workflows/dev-cycle/gate_two.forge`): two-state lifecycle (`Gate2Phase: idle ↔ waiting_approval`, gate_one.forge:103-105), `subscribe PlanReady` (NOT `correlate on PlanReady.issue_id mode:wake` — see runtime-quirk note below), `subscribe ApprovalResponse` (filtered by `requires request_id == "plan-{memory.issue_id}"`), `timer impl_approval_timeout: 300s` reminder beat with `memory.timeout_ticks: Number` counter (5-minute hardcode is deliberate — `timer X: <duration>` is parse-time literal). `request_id` strategy is `"plan-{issue_id}"` per the issue DoD; the `requires lifecycle == idle` guard at the top of `on PlanReady` enforces single-approval-in-flight per issue. **Auto-approve bypass** (`[gates] start_implementation = false`): gate_two emits `ImplementationApproved` immediately with `decision_by: "auto (policy)"`, no PostApproval — matches gate_one's bypass shape verbatim. **Approval timeout** (DoD: "escalate if no response within window"): the 300s timer increments `timeout_ticks`; once `next_ticks * 5 >= memory.config.gates_start_implementation_timeout_mins`, the agent emits `WardenEscalation(agent_id: "gate_two", cause: "approval_timeout", ...)` plus `ImplementationRejected(decision_by: "system", comment: "no response in {n}m")` plus a `:hourglass:` PostMessage and transitions back to idle (mirrors gate_one.forge:202-218). **Channel routing decision:** new `[slack] approval_channel` field on `CloneDevConfig` (`SlackSection.approval_channel` in `src/runtime/clone_dev_config.rs`, `slack_approval_channel: Text` mirror in `workflows/clone-dev/shared/types.forge:185-220`) — when set, every plan-approval card and confirmation message routes to that channel; when empty (the default), gate_two falls back to the per-issue `PlanReady.channel` (the pr-review-bot per-issue routing pattern). The decision lives in a new `pure approval_channel_for(cfg, fallback) -> Text` helper at the top of `gate_two.forge`. **Config surface:** four new fields on `CloneDevConfig` mirroring T10.1's gate_one shape — `gates_start_implementation: Bool` (defaults true), `gates_start_implementation_timeout_mins: Number` (defaults 30.0), `slack_approval_channel: Text`, `defaults_max_plan_revisions: Number` (defaults 3.0); `ResolvedRepo.max_plan_revisions: f64` carries the per-repo override. Three new constants (`DEFAULT_GATES_START_IMPLEMENTATION = true`, `DEFAULT_GATES_START_IMPLEMENTATION_TIMEOUT_MINS = 30.0`, `DEFAULT_MAX_PLAN_REVISIONS = 3.0`) keep pre-T10.2 TOML files valid. The FORGE-side `RepoConfig` and `CloneDevConfig` records in `workflows/clone-dev/shared/types.forge` extend with the matching fields in the same order `to_forge_record` emits them. **Wiring:** `workflows/dev-cycle/main.forge` adds `gate_two` to `dev_lead.manages [...]` (8 agents now, was 7) and to `system forge_dev` `use { ... }` between `plan` and `impl`. `workflows/clone-dev/main.forge` adds `gate_two` to `org_warden.manages [...]` (13 agents now, was 12) and to `system clone_dev_system` between `plan` and `impl`. **System-pipeline-arrow runtime-quirk note** (live-smoke surface contact): the `>>` system DAG arrow forwards every event a left-side agent emits to the right-side agent, regardless of whether the right-side agent has a matching `subscribe`. Adding `plan >> gate2 >> impl` caused gate_two to receive the planner's `PostMessage` emit (the "Plan drafted for..." status update) and crash because gate_two has no `on PostMessage` handler. The fix is to keep `gate_two` out of the `>>` chain and rely on bus subscriptions for the `PlanReady → gate_two → ImplementationApproved → implementer` flow — which is the existing gate_one pattern in `clone-dev/main.forge` (gate_one is in `org_warden.manages` but not in any `>>` arrow). Final shape: `plan >> impl >> test >> review` in dev-cycle, `mm >> plan >> impl >> test >> review` in clone-dev. **Correlate-mode-wake runtime-quirk note** (same live-smoke session): `correlate on PlanReady.issue_id mode: wake` registered gate_two as a target for non-PlanReady events that share an `issue_id` field — specifically PostMessage with `target_agent: gate_two` despite PostMessage having no issue_id. Replacing with plain `subscribe PlanReady` fixed the spurious delivery and didn't lose semantics for the smoke flow (per-issue correlation could revisit if multi-issue interleaving becomes a concern; the test cases pass with plain subscribe). Both quirks deserve runtime-side issues but were unblocked here without runtime changes. the header-comment file inventory grows a `dev-cycle/gate_two.forge` block parallel to gate_one's, and the `cargo run -- serve` invocation example gains the new `-s workflows/dev-cycle/gate_two.forge` source line. Both `forge.project.toml` files (`workflows/dev-cycle/` and `workflows/clone-dev/`) add `gate_two.forge` to `[build].sources`. `examples/validation.toml`'s two clone-dev / dev-cycle merge cases extend their `paths = [...]` with `workflows/dev-cycle/gate_two.forge` and append the `T10.2 #368` suffix to their case `name`s so the test names reflect coverage. **Config:** `workflows/dev-cycle/clone-dev.toml` gains `[slack] approval_channel = ""`, `[gates] start_implementation = true / start_implementation_timeout_mins = 30`, `[defaults] max_plan_revisions = 3`. **Tests:** 6 new `tests/clone_dev_gate_two_tests.rs` integration cases mirror the `clone_dev_gate_one_tests.rs` harness (ENV_LOCK + per-test fixture config under `/tmp/forge-gate-two-{pid}-{name}/` + `gate_probe` agent). Cases: `plan_ready_approval_emits_post_approval_then_implementation_approved` (PlanReady → exactly one PostApproval(request_id == "plan-{issue_id}") with title "Start implementation: ..."; ApprovalResponse(approved=true, comment="alice") → exactly one ImplementationApproved(decision_by="alice") plus :white_check_mark: PostMessage); `plan_ready_rejection_emits_implementation_rejected` (approved=false → ImplementationRejected(comment="bob", decision_by="bob") + :x: PostMessage, no ImplementationApproved); `auto_approve_bypass_skips_post_approval` (gates_start_implementation=false → ImplementationApproved(decision_by="auto (policy)") emitted immediately, no PostApproval); `revision_path_planner_re_emits_plan_ready_until_bound` (composes the planner + gate_two + probe; max_plan_revisions=2 → first two rejections re-emit PlanReady, third escalates and emits no further PlanReady — proves both the loop and the bound); `stale_approval_response_ignored` (ApprovalResponse with mismatched request_id is dropped by the `requires request_id == "plan-{memory.issue_id}"` filter); `approval_channel_overrides_per_issue_channel` (slack_approval_channel="C-reviewers" → both PostApproval and the confirmation PostMessage route to that channel rather than PlanReady.channel). 4 new `clone_dev_config` unit cases (`gates_start_implementation_defaults_when_omitted` proves Option-with-unwrap_or fallbacks; `gates_start_implementation_honors_authored_values` covers all four new fields end-to-end; `per_repo_max_plan_revisions_overrides_default` proves the merge ladder; `to_forge_record_emits_gate_two_fields` confirms FORGE-record emission for all new flat fields including the per-repo override). The 5-minute approval_timeout escalation path is exercised in the live smoke rather than the unit harness — same constraint gate_one documented (no deterministic FORGE timer fast-forward). **Real-LLM live test** (`tests/clone_dev_gate_two_live_tests.rs`, gated on `FORGE_LLM_LIVE=1` + `ANTHROPIC_API_KEY` per `tests/sensei_live_tests.rs:30-65`): one case `replan_with_real_llm_produces_revised_plan` boots the planner against real Anthropic Haiku, asserts an initial PlanReady arrives, injects `ImplementationRejected(comment="The plan doesn't address the test_cmd; please add an explicit cargo test step")`, and asserts (a) a fresh PlanReady is emitted, (b) the new plan_text differs from the first, (c) the new plan contains "test"/"cargo"/"verify" indicating the LLM consumed the rejection feedback. The mock `revision_path_planner_re_emits_plan_ready_until_bound` case proves wiring; this case proves the planner *actually* re-plans against feedback. **Real Slack + GitHub live smoke** (`tests/clone_dev_gate_two_live_smoke.rs`, establishes the live-smoke automation pattern that gate_one's CHANGELOG only documented): `live_gate_two_posts_real_slack_approval_card` (gated on `FORGE_SLACK_LIVE=1` + `SLACK_BOT_TOKEN` + `FORGE_SLACK_TEST_CHANNEL`) boots gate_two + slack_adapter with the real `skills/slack` SkillRegistry, fires PlanReady, polls Slack `conversations.history` for the "Start implementation: {issue_id}" marker, and cleans up via `chat.delete`; `live_full_dev_cycle_creates_github_branch` (gated on FORGE_LLM_LIVE + FORGE_SLACK_LIVE + `FORGE_GITHUB_LIVE=1` + `GITHUB_TOKEN` + `FORGE_GITHUB_TEST_REPO`) drives the full Slack approval round-trip via the same in-process bus mechanism (publishing ApprovalResponse directly is equivalent to what `/webhook/approval` does), then best-effort polls GitHub for the implementer-created branch via `gh api repos/.../branches/{branch}` and cleans up via `gh api -X DELETE`. The webhook simulation trick — POSTing to `/webhook/approval` (or, in the test harness, publishing ApprovalResponse directly to the bus) instead of waiting for a real Slack button click — sidesteps the ngrok dependency that gate_one's smoke required. **Out of scope:** Slack interactive-component **modal** for the approver to edit the plan before approving (same reason as Gate 1: `skill.slack` doesn't have a modal builder); per-org auto-approve targeting (DoD's "for configured orgs" — v1 is global toggle); surfacing `decision_by` / `comment` on the existing `TaskCompleted` learning event (wait for a learning-loop consumer that needs it); dynamic `timer X: <config>` durations (FORGE timer durations are parse-time literals — the 5-minute reminder beat is hardcoded and config-driven escalation runs against a tick counter); replacing the existing `draft_plan` task with a unified `plan_or_replan` (kept parallel — `draft_plan` for the initial pass, inline `reason for plan` call for the revise pass, smaller blast radius). With this PR landing, the dev-cycle pipeline has both Gate-1 (issue creation) and Gate-2 (implementation start) human approval steps wired end-to-end; the next track-10 task is whatever gates remain in the pipeline (PR merge approval is already covered by the reviewer's existing `PostApproval` flow). **Live-smoke evidence:** real end-to-end run on 2026-05-10 against `ncmlabs/forge-playground` + workspace `#test` channel (`{REDACTED-CHANNEL-ID}`) + Anthropic Sonnet 4.6: `POST /dev_cycle?issue_id=smoke-1778433326...` → planner drafted plan in 4.9s via real Sonnet → gate_two posted real Slack approval card to `#test` (`chat.postMessage` 263ms) → `POST /webhook/approval` with `request_id=plan-smoke-1778433326, approved=true, comment=smoke-runner` returned 200 → gate_two emitted ImplementationApproved (decision_by=smoke-runner) → implementer cloned `forge-playground` and pushed real branch `clone-dev/smoke-1778433326` to GitHub (sha `fc5f485eaebda6ded8738d274f768b3a10687aee`, verified via `gh api repos/ncmlabs/forge-playground/branches/clone-dev/smoke-1778433326`) — full chain from POST to branch creation in ~30s. Cleaned up via `gh api -X DELETE` and `chat.delete`. (#368)
- Stage-1 Gate-1 approval flow for the clone-developer track (T10.1, #367). New `workflows/clone-dev/stage1/gate_one.forge` is the human-in-the-loop bridge between T9.3's `solution_proposer` (emits `ProposalReady`) and T9.4's `issue_creator` (subscribes `ProposalApproved where kind == "propose_issue"`) — replacing the operator-driven `smoke_propose_approved` stand-in with a real Slack approve/reject button gate. The agent reuses everything that already exists: the runtime's `/webhook/approval` endpoint at `src/runtime/http_server.rs:1985-2083` (publishes `ApprovalResponse(request_id, approved, comment)` to the bus from both Slack form-encoded `value: "approved:{request_id}"` button payloads and JSON bodies; line 1939-1942 parses the Slack value), `slack_adapter`'s `PostApproval(channel, title, context, callback_url, request_id, thread_ts)` consumer at `examples/agents/slack-adapter/agents.forge:29-35` which calls `skill.slack.send_approval` (curl + Block Kit, no new skill needed), and the canonical lifecycle pattern from `examples/agents/approval-gate/main.forge:73-140` (states + retry-then-escalate timer). `ApprovalResponse` is **not** redeclared in `workflows/clone-dev/shared/events.forge` — the dev-cycle assembly already sources `workflows/dev-cycle/agents.forge` which declares it at line 117 (the `reviewer` agent in T3.1 #298 first introduced the contract); the merge checker at `examples/validation.toml:335-354` now catches duplicate-symbol regressions across the full assembly. **Fork by kind** (issue DoD bullet "On approval: fork by `kind` — answer posts the reply, small_action runs the action, propose_issue triggers T9.4"): `on ProposalReady` runs flat `if`s on `kind` per the existing FORGE convention (mastermind_intake.forge:118-137 sets the precedent); `kind == "answer"` emits `PostMessage(channel: memory.channel, text: content, thread_ts)` directly into the originating Slack thread (no approval — these are read-only summaries already shown by intake's per-Finding stitch-back); `kind == "small_action"` emits a stub `PostMessage` plus a new placeholder event `SmallActionApproved(thread_ts, channel, content, evidence_refs)` declared in `shared/events.forge` for the future action runner to subscribe (no approval gate yet — no real action runner ships in T10.1, the placeholder fixes the contract); `kind == "propose_issue"` is the only path that goes through Slack approval. **propose_issue path:** if `[gates] create_issue == false` (new toggle) the gate auto-approves immediately by emitting `ProposalApproved` with the derived `repo`/`title`/`body` and a `say` audit line ("auto-approving (gates_create_issue=false)") — matches the issue DoD's "auto-approves with `decision_by: 'auto (policy)'`" bullet without rippling decision metadata into the existing 8-field `ProposalApproved` schema (T9.4's `issue_creator` at `workflows/clone-dev/stage1/issue_creator.forge:65` destructures all 8 positionally; rippling would touch the smoke endpoint and `tests/clone_dev_issue_creator_tests.rs`); auto-approve is exercised by the `auto_approve_bypass_skips_post_approval` integration case. Otherwise the agent transitions to `waiting_approval`, builds an `approval_context = "Title: {title}\nRepo: {repo}\n\n{body}"`, emits `PostApproval(channel: memory.channel, title: "Create issue: {title}", context, callback_url: "http://localhost:3300/webhook/approval", request_id: thread_ts, thread_ts)`, starts the `approval_timeout` timer, and waits. `proposal_id` collapses to `thread_ts` per the single-proposal-in-flight invariant: the `requires lifecycle == idle on fail: give "approval already in flight"` guard at the top of `on ProposalReady` blocks a second proposal from clobbering the first, and the `requires request_id == memory.thread_ts on fail: give "stale response"` filter on `on ApprovalResponse` discards stale callbacks (mirrors the dev-cycle reviewer's pattern at `workflows/dev-cycle/agents.forge:768`); no separate proposal_id field needed in `ProposalReady`, no T9.3 producer changes. **Repo / title / body derivation** (issue DoD: human approver supplies repo/title/body in the Slack approval UI; in v1 we don't have a Slack modal builder): `[github] default_repo` is the new single-repo destination (`GithubSection.default_repo` in `src/runtime/clone_dev_config.rs`, exposed as `github_default_repo: Text` on the `CloneDevConfig` FORGE record at `workflows/clone-dev/shared/types.forge:201-207` and threaded through `to_forge_record`); `title` derives from a new `pure first_sentence_truncated(content, limit)` helper that splits `content` on `". "` and word-truncates the head to fit (FORGE has no substring primitive — the helper accumulates words until the next would overshoot, then `.trim()`s the leading space; falls back to the unsplit head if no word fits); `body` derives from a new `pure build_issue_body(content, evidence_refs)` helper that renders `content + "\n\nEvidence:\n"` followed by a `- {ref}\n` bullet per `evidence_refs` entry. Two new gate config knobs on `[gates]` (`GatesSection.create_issue: Option<bool>` defaulting to `true`, `create_issue_timeout_mins: Option<f64>` defaulting to `30.0`) join the existing `require_approval_for` and `auto_approve_labels`; both surface as flat `gates_create_issue: Bool` and `gates_create_issue_timeout_mins: Number` on the FORGE record, matching the same flat-naming convention slack/labels/budget/defaults already use. **Approval timeout** (DoD: "escalate if no response within window"): `timer approval_timeout: 300s` (5 minutes) runs as a hardcoded reminder beat — the agent has a `memory.timeout_ticks: Number` counter that increments on each `approval_timeout.expired`; once `next_ticks * 5 >= memory.config.gates_create_issue_timeout_mins`, the agent emits `WardenEscalation(agent_id: "gate_one", cause: "approval_timeout", detail: "request {thread_ts} timed out after {elapsed_mins}m", channel)` plus `ProposalRejected(rejection_reason: "timeout", decision_by: "system", comment)` plus a `:hourglass:` PostMessage and transitions back to `idle`; otherwise it emits a reminder PostMessage and restarts the timer for the next 5-minute beat (mirrors the `approval-gate` pattern at `main.forge:131-133`). The 5-minute hardcode is deliberate — FORGE's `timer X: <duration>` is a parse-time literal, not a config-driven expression today; counting ticks against config gives operators per-org control of the budget without runtime changes. New event `ProposalRejected(thread_ts, channel, kind, rejection_reason, decision_by, comment)` declared in `shared/events.forge` is the terminal "no" path (gate_one is the sole producer in v1; no consumer beyond SSE/audit, but the contract is fixed for future learning loops that observe rejections). **Reserved-keyword landmine**: the field is `rejection_reason`, not `reason` — `reason` is a hard FORGE keyword (used by `reason "..." for <phase>`), declaring it as an event field passes the parser silently up to the next event (the parser treats `reason: Text` as the start of a new top-level construct, then errors with a confusing "expected ident" pointing at the line *after* the offending field); landed via real-world surface contact during T10.1 development, documented here so future event-schema authors know to avoid the trap. **Wiring** in `workflows/clone-dev/main.forge`: `gate_one` joins `investigators_ward.manages [...]` (6 agents now, was 5 — same risk profile as the proposer/issue_creator: narrow scope, one external surface per call, the agent's own `if stuck for 3 turns` block already targets `escalate to investigators_ward`), gains a `gate: gate_one` binding in `system clone_dev_system use { ... }` between `proposer` and `issuer` reflecting its place in the pipeline, the header-comment file inventory grows a stage1 entry mirroring the issue_creator block, and the `cargo run -- serve` invocation example gains the new `-s workflows/clone-dev/stage1/gate_one.forge \` line between `solution_proposer` and `issue_creator`. `workflows/clone-dev/forge.project.toml`'s `[build].sources` array gains `stage1/gate_one.forge` so `forge run --manifest` picks it up; `examples/validation.toml`'s clone-dev top-level assembly case adds the new path (its name string also extends the `(...; T10.1 #367)` suffix so the test name reflects coverage). The pre-existing `smoke_propose_approved` endpoint at `main.forge:212-219` stays alive next to a new `smoke_proposal_ready(thread_ts, channel, kind, content)` endpoint as a parallel ops/test injection path: the new one fires `DevOpsRequest` first (seeds `gate_one`'s memory.channel via its `correlate on DevOpsRequest.thread_ts mode: wake` clause) then `ProposalReady`, driving the gate end-to-end without the LLM stack; the old one bypasses `gate_one` entirely so operators can keep emergency-issuing `ProposalApproved` directly when the gate is misbehaving and integration tests can drive `issue_creator` in isolation. **`workflows/dev-cycle/clone-dev.toml`** gains `[github] default_repo = "ncmlabs/forge"` and a new `[gates]` block with `create_issue = true` and `create_issue_timeout_mins = 30` plus a comment header documenting the toggles. **Drive-by fix** discovered during the live smoke: `solution_proposer.forge`'s `parse_labels_csv` helper now `.trim()`s each split chunk before the empty-length check — the LLM frequently emits `"clone-dev:ops, clone-dev:impl"` with a space after the comma, and `gh issue create --label ' clone-dev:impl'` rejects the leading-space label as "not found", which surfaced as two consecutive `IssueCreatorRetry` failures and a `WardenEscalation` posted into `#test` during the first smoke run. One-line fix; the trim is the only correct behavior for a CSV parser anyway. Tests: 5 new `tests/clone_dev_gate_one_tests.rs` integration cases mirroring the `clone_dev_issue_creator_tests.rs` harness (compose source + types.forge + a `gate_probe` agent that re-`say`s observed outputs + a per-test fixture `clone-dev.toml` written under `/tmp/forge-gate-one-{pid}-{name}/` and pointed at via `FORGE_CLONEDEV_CONFIG`, with a `static ENV_LOCK: Mutex<()>` to serialize cargo's parallel test threads since env mutations are process-global). Cases: `propose_issue_approval_emits_post_approval_then_proposal_approved` (DevOpsRequest seeds channel → ProposalReady fires → assert exactly one `PostApproval(request_id == thread_ts)` with title "Create issue: ..." and context containing "Evidence:"; then publish `ApprovalResponse(approved=true, comment="alice")` → assert exactly one `ProposalApproved` carrying the fixture `repo=test-org/test-repo` plus a `:white_check_mark:` PostMessage naming alice); `propose_issue_rejection_emits_proposal_rejected` (same setup, `approved=false` → `ProposalRejected(rejection_reason="human", decision_by="bob")` plus `:x:` PostMessage, no ProposalApproved); `auto_approve_bypass_skips_post_approval` (fixture `gates_create_issue=false` → ProposalApproved emitted immediately, no PostApproval, audit `say` mentions "auto-approving"); `answer_kind_posts_directly_no_approval` (kind=`answer` → PostMessage with content lands in the originating thread, no PostApproval, no ProposalApproved); `small_action_kind_posts_stub_and_emits_placeholder` (kind=`small_action` → stub PostMessage + `SmallActionApproved` emitted). 3 new `clone_dev_config` unit cases (`parses_all_sections` extended to cover the new `[github] default_repo` + `[gates] create_issue,create_issue_timeout_mins`; `gates_create_issue_defaults_when_omitted` proves the `Option`-with-`unwrap_or` defaults; `to_forge_record_emits_gate_one_fields` confirms the three new fields appear on the FORGE record with the right types). The 5-minute approval_timeout escalation path is exercised in the real-LLM smoke run (deterministic timer-tick injection from a Rust test harness isn't available today). **Real-LLM live smoke** (per the principle-honest "Always `forge run` examples before claiming done" workflow): full chain ran end-to-end against real Anthropic Sonnet 4.6 + a real Slack workspace + real GitHub via `gh auth token` against `ncmlabs/forge-playground`. A real `@bot` mention in `#test` walked through `slack_devops_monitor` → `mastermind_intake` (classification) → `ops_investigator` (Sonnet investigation with concrete next-check guidance) → `solution_proposer` (Sonnet draft, 2s quiet-window debounce, kind=propose_issue, 2 labels) → `gate_one` (transitioned to waiting_approval, emitted PostApproval) → `slack_adapter` (rendered the Block Kit Approve/Reject card in the test channel via `skill.slack.send_approval` to `chat.postMessage`) → human approver clicked Approve in Slack → ngrok tunneled the POST to `localhost:3300/webhook/approval` → the runtime's webhook handler emitted `ApprovalResponse(request_id=<thread_ts>, approved=true, comment=<approver>)` → `gate_one` woke (filtered by `requires request_id == memory.thread_ts`), cancelled the timer, emitted `ProposalApproved` with the derived repo/title/body → `issue_creator` called `skill.github.create_labeled_issue` → real issue filed in `ncmlabs/forge-playground` with all three labels intact (`clone-dev`, `clone-dev:ops`, `clone-dev:impl` — the trim fix landed correctly) → `:white_check_mark: Approved by <approver>` reply threaded back into the originating Slack thread. Total chain latency from approval click to issue creation: ~1.4 seconds. Audit/decision metadata captured in the `say` log per design (event schema unchanged). **Out of scope:** Slack interactive-component **modal** (DoD's "human approver supplies repo/title/body" — v1 derives them from `[github] default_repo` + content, the modal builder isn't in `skill.slack` today and adding it would dwarf this slice); per-org auto-approve targeting (DoD's "for configured orgs" — v1 is single-org via the global `gates_create_issue` toggle, per-org would need `[orgs."<id>".gates]` overrides on the loader); decision_by/comment surfaced on the `ProposalApproved`/`ProposalRejected` audit events (carried only in `say` for v1 — adding to ProposalApproved ripples into issue_creator and the smoke endpoint, deferred until a learning-loop consumer needs it); dynamic `timer X: <config>` durations (FORGE timer durations are parse-time literals, the 5-minute reminder beat is hardcoded and the configurable timeout budget is enforced via the tick counter); the `request_approval` named-command surface from the approval-gate example (not needed — gate_one is event-driven, not RPC-driven). T10.1 closes the producer side of the `ProposalApproved` event that T9.4 has been waiting for since #365; with this PR landing, the Stage-1 → Gate-1 → Stage-2 hand-off is wired end-to-end and the next track-9 task is T10.2 (whatever lands the small_action runner that consumes `SmallActionApproved`). (#367)
- Stage-1 `slack_devops_monitor` for the clone-developer track (T9.5, #366). New `workflows/clone-dev/stage1/slack_devops_monitor.forge` is the production input to the Stage-1 mastermind: it polls a Slack channel every 30s via `skill.slack.detect_mentions`, parses each new mention into the `(channel, user, text, thread_ts, message_ts)` shape that `mastermind_intake` (T9.1, #362) already correlates on, and emits `DevOpsRequest` for it to consume. Replaces the smoke endpoint stand-in `endpoint devops_request` (added in commit `e6ea7a0` as the explicit T9.5 placeholder) — that endpoint stays alive next to the new monitor as a parallel ops/test injection path so integration tests can drive the consumer half without a Slack workspace and the comment block above it is retitled accordingly. Transport choice (DoD said pick polling OR Slack Events API push and document): polling, mirroring the canonical `examples/agents/slack-responder/main.forge:95-118` pattern (timer + `last_seen_ts` cursor) — no new HTTP/HMAC code path, well within Slack tier-2 rate limits (20 req/min) at a 30s cadence; `read_history` is invoked transitively by the LLM resolving `detect_mentions` per the skill contract at `skills/slack/SKILL.md`. Channel target: new `[slack].devops_channel` field on `CloneDevConfig` (`SlackSection.devops_channel` in `src/runtime/clone_dev_config.rs`, `slack_devops_channel: Text` mirror in `workflows/clone-dev/shared/types.forge:185-189`, threaded through `to_forge_record` so `memory.config.slack_devops_channel` is the production read site — same access pattern T8.4 (#359) and T8.5 (#360) use). The channel ID (`C…`) is stored as a raw string rather than env-indirected because channel IDs are non-secret; `slack_bot_token` and `slack_signing_secret` continue to env-indirect through `bot_token_env`/`signing_secret_env`. Empty-string default keeps every pre-T9.5 `clone-dev.toml` valid. **Dedupe (DoD: "same `message_ts` processed at most once even if poll cycles overlap"):** belt-and-suspenders — the `last_seen_ts` cursor handles the 99% case via Slack's server-side `oldest` filter, and a bounded `seen_message_ts: Text[]` set (cap 256, FIFO trim) handles the explicit overlap case the DoD calls out. **Warden (DoD: "`on budget` → pause polling, escalate"):** the agent inherits `org_warden`'s ladder declared in `workflows/clone-dev/main.forge:109-122` (`on budget: nudge, all / after 1: restart / after 3: escalate`); `restart` re-enters `on start`, which is the de-facto "pause polling" since FORGE has no explicit `pause` primitive today. The agent itself carries the `if stuck for 3 turns → emit WardenEscalation → escalate to org_warden` block matching the issue_creator/investigator pattern. **Internal-event fan-out:** because `skill.slack.detect_mentions` returns Text (per `skills/slack/SKILL.md` capability frontmatter — no executor block, free-form LLM-resolved JSON) and FORGE has no JSON-parse primitive, the agent uses a `reason ... for classify` task `extract_devops_mentions(payload)` to project mentions into pipe-delimited tuples (`MESSAGE_TS|||THREAD_TS|||USER|||TEXT`, mirroring the triple-pipe convention solution_proposer.forge introduced for KIND|||CONTENT|||LABELS_CSV at line 31). The polling control flow then fans out via two new internal events declared in `workflows/clone-dev/shared/events.forge`: `SlackMonitorPayload(payload)` separates `when payload.sure -> <single inline statement>` from the multi-statement parse + iterate stage, and `SlackMentionParsed(msg_ts, thread_ts, user, text)` separates the per-line iteration from the dedup + emit + memory-update stage so neither handler exceeds FORGE's 3-level nesting limit (do → if/for → leaf-only at i4). Same internal-event scaffolding pattern issue_creator (#365) uses for `IssueCreator{Succeeded,Retry,Exhausted}`; not part of the public stage1 contract (subscribed to only by slack_devops_monitor itself). Skill allow-list is narrow: `allows skill.slack.detect_mentions` (single-capability rather than `skill.slack.*` wildcard) since this is the only Slack surface this agent touches; honors the principle-honest skill allow-listing T9.2 (#363) introduced. Two new pure helpers ride along: `mention_field(line, idx)` returns positional pipe-separated field with empty-string fallback (graceful degradation on malformed extraction); `bounded_append(items, add, cap)` does cap-bounded append with FIFO trim using the same `i = i + 1` counter idiom `target_for_suffix` in `label_router.forge:78-83` already uses. Wiring in `workflows/clone-dev/main.forge`: `slack_devops_monitor` joins `org_warden.manages [...]` (12 agents now, was 11 — same risk profile as `mastermind_intake`: single external skill call producer); gains a `monitor: slack_devops_monitor` binding in `system clone_dev_system use { ... }` as a source (no `>>` edge change since the monitor is upstream of the existing pipeline); the header-comment file inventory and the `cargo run -- serve` invocation example both gain the new `-s` source line; the comment block above `endpoint devops_request` swaps its "stands in for the future T9.5" wording for "parallel injection path next to T9.5 (#366)" to reflect coexistence. Tests: 3 new `clone_dev_config` unit cases (`parses_slack_devops_channel`, `slack_devops_channel_defaults_to_empty`, `to_forge_record_emits_slack_devops_channel`) plus an extension to the existing `parses_all_sections` fixture; the example validation manifest's clone-dev top-level assembly case at `examples/validation.toml:335-354` adds the new file path so `cargo test --test example_validation_tests` proves the merged stage1+stage2+dev-cycle+slack-adapter program parses + checks green. **Out of scope:** end-to-end live Slack integration test (the DoD bullet "post a mention in a test channel → DevOpsRequest event observed → no duplicates on second poll cycle" requires a real workspace token and a test channel — verifiable via `forge serve` with `[slack].devops_channel = "<C_test>"` and a real test-workspace `SLACK_BOT_TOKEN`; the smoke endpoint at `/devops_request` covers the consumer half end-to-end on demand without Slack); mocking `skill.slack.detect_mentions` for a hermetic dedup integration test (the skill is LLM-resolved free-form per its frontmatter; an in-process fake would need to swap the executor at the resolver layer, larger than this slice); a second `[slack]` channel for project-channel input (per the parent T9.5 issue scope, this PR only delivers the DevOps channel — the project-channel monitor will be its own future ticket if separate input semantics matter). T10.1 (Gate-1 approval flow) remains the next track-9 task; this monitor closes the producer side of the Stage-1 input surface that mastermind_intake's consumer side has been waiting on since T9.1. (#366)
- Stage-1 `issue_creator` for the clone-developer track (T9.4, #365). New `workflows/clone-dev/stage1/issue_creator.forge` consumes `ProposalApproved(thread_ts, channel, kind, repo, title, body, suggested_labels[], evidence_refs[])` events emitted by the future Gate-1 (T10.1) approval flow and, when `kind == "propose_issue"`, calls `skill.github.create_labeled_issue(repo, title, body, composite_labels_csv)` to actually file the labeled issue Stage-2's `label_router` is waiting for. The composite labels CSV is built inline by an `if lbl.length > 0`-gated `for` loop appending to a `"clone-dev"` seed (so the runtime sees the canonical `clone-dev,<suggested...>` shape that mastermind's `on CrossProjectRequested` already uses at `workflows/clone-dev/shared/mastermind.forge:164`); the `IssueCreated` event payload carries the unwrapped `["clone-dev"] + suggested_labels` array instead so downstream observers don't have to re-split. Two new public events on `workflows/clone-dev/shared/events.forge` declare the contract: `ProposalApproved` (subscriber-side schema for T10.1 to produce against — fields beyond `ProposalReady`'s set, namely `repo` / `title` / `channel`, live here because they're populated from the human approver's input in the Slack approval UI, not from T9.3's content-only proposer) and `IssueCreated(thread_ts, repo, issue_url, labels[], creator)` for audit. Retry policy from the DoD ("retry once, then escalate via warden") is implemented as a four-handler state machine driven by three new internal events also declared in `events.forge` — `IssueCreatorSucceeded`, `IssueCreatorRetry`, `IssueCreatorExhausted` — because FORGE's `when ... ->` is single-inline-statement (memory note: "memory_update_stmt is NOT in statement_inline") and the multi-emit success path (`IssueCreated` + `PostMessage` together) plus the multi-emit failure path (`WardenEscalation` + `escalate to`) each need a dedicated flat handler rather than a nested `if .sure / else / if .sure / else` (live verification: the obvious `if url.sure` shape compiled but errored at runtime the moment the skill returned, evidence in the SSE trace at `HandlerCompleted status="error"` immediately after `skill_return`). The state machine: `on ProposalApproved → first skill call → when sure → emit IssueCreatorSucceeded; else → emit IssueCreatorRetry`; `on IssueCreatorRetry → second skill call → when sure → emit IssueCreatorSucceeded; else → emit IssueCreatorExhausted`; `on IssueCreatorSucceeded → emit IssueCreated + emit PostMessage`; `on IssueCreatorExhausted → emit WardenEscalation + escalate to investigators_ward`. Confirmation back into the originating Slack thread routes through the existing `slack_adapter` adapter pattern (T3.1 #298) — `PostMessage(channel: <from approval>, text: "Issue created: {url}", thread_ts: <propagated>)` lands as a threaded reply because slack_adapter branches on `thread_ts != ""` (`examples/agents/slack-adapter/agents.forge:180`). Skill allow-list is narrow: `allows skill.github.create_labeled_issue` (single-capability rather than the `skill.github.*` wildcard the investigators use) since this is the only github surface this agent touches. Wiring in `workflows/clone-dev/main.forge`: `issue_creator` joins `investigators_ward.manages [...]` (5 agents now, was 4 — same risk profile as the proposer: narrow scope, single external skill call, the agent's own `if stuck for 3 turns` block already targets `escalate to investigators_ward`), gains an `issuer: issue_creator` binding in `system clone_dev_system use { ... }`, and is added to the `cargo run -- serve` invocation example. Drive-by closes a pre-existing wiring gap: `workflows/clone-dev/forge.project.toml`'s `[build].sources` array previously listed only `shared/` and `stage2/` files, so T9.1/T9.2/T9.3 stage1 code only ran through test compose harnesses and was unreachable via `forge run --manifest`; this PR adds all six `stage1/*.forge` files (`mastermind_intake`, three investigators, `solution_proposer`, the new `issue_creator`) to the manifest. Tests: 3 new `tests/clone_dev_issue_creator_tests.rs` integration cases following the `tests/skill_failure_live_test.rs` template (load real `skills/github/SKILL.md`, mutate one capability's deterministic-executor argv per test — `printf "%s" <stub URL>` for success / `false` for failure — so we exercise the same `SkillExecutor::execute_deterministic` path production hits with no LLM and no network). Cases: happy path → exactly one `IssueCreated` carrying `creator=clone-dev` and `labels_count=2` (`clone-dev` + 1 suggested) plus one `PostMessage` whose text references the stub URL and whose `thread_ts` matches the originating thread; `kind=answer` → no `IssueCreated`, no `PostMessage`, no `WardenEscalation` (proves the `subscribe ProposalApproved where kind == "propose_issue"` filter is exclusive); both attempts fail → exactly one `WardenEscalation` with `cause=github_create_failed`, no `IssueCreated`. **Out of scope:** the retry-then-success path (first attempt fails, second succeeds) is not covered by the deterministic-argv stub since it's stateless; the same agent code handles attempt #1 and attempt #2 with identical control flow, so the success-emit call site is covered by case 1 and the retry-call call site is covered by case 3. Stateful flaky-skill simulation is left for an end-to-end test against a live `gh` retry harness. T10.1 (Gate-1 approval flow) becomes the producer of `ProposalApproved` and is the next track-9 task; until it lands, the issue-creator's input surface is exercised by the test harness firing `ProposalApproved` directly through the EventBus. (#365)
- Stage-1 `solution_proposer` for the clone-developer track (T9.3, #364). New `workflows/clone-dev/stage1/solution_proposer.forge` aggregates per-thread Findings emitted by the T9.2 (#363) investigators into a single `ProposalReady(thread_ts, kind, content, suggested_labels[], evidence_refs[], confidence)` event — the structured input the future Gate-1 (T10.1) approval flow will consume. Pattern: `correlate on Finding.thread_ts mode: wake` to bind one persistent proposer instance per Slack thread (CorrelationDriver, #334), `timer quiet_window: 2s` reset on every Finding arrival to debounce, and on `quiet_window.expired` a single `reason for plan` (resolves through `[llm.routing].plan` per T8.6, #361) drafts the proposal as one line `KIND|||CONTENT|||LABELS_CSV` (triple-pipe delimiter mirroring `examples/agents/pr-history-miner/main.forge:211` to avoid collision with `|` chars in summaries). `kind` ∈ {answer, small_action, propose_issue}; `suggested_labels` is populated only for `propose_issue`, with the LLM picking 1–2 labels from the fixed `clone-dev:plan / impl / review / security / ops` vocabulary that already drives Stage-2 routing (`workflows/clone-dev/stage2/label_router.forge` + `[labels.routing]` in `clone-dev.toml`). Pure helper `parse_labels_csv` drops empty CSV entries so `kind=answer` (which yields a trailing-empty CSV) leaves `suggested_labels` cleanly empty. Confidence aggregates as a running mean (`confidence_sum / findings_count`) — deliberately avoids `Number[]` since the type is unused elsewhere in the repo today. New `ProposalReady` event in `workflows/clone-dev/shared/events.forge` documents the contract; the existing `Finding` event is unchanged so investigators ship as-is. `mastermind_intake`'s per-Finding Slack stitch-back stays in place — this PR is **additive**, not a replacement; T10.1 will swap the consumer when it lands. Wiring in `workflows/clone-dev/main.forge`: `solution_proposer` joins `investigators_ward.manages [...]` (same risk profile as the three investigators — reason-only, narrow scope; the agent's `if stuck for 3 turns` block already targets `escalate to investigators_ward`), gains a `proposer: solution_proposer` binding in `system clone_dev_system use { ... }`, and is added to the `cargo run -- serve` invocation example. No `clone-dev.toml` change needed (`plan = "sonnet"` already exists from T8.6). Tests: 4 new `tests/clone_dev_proposer_tests.rs` integration cases mirroring the `clone_dev_investigator_tests.rs` harness (compose source + MockProvider on the `plan` phase chain + EventBus + InstanceRegistry + drain SSE frames). Because the runtime's `event_emit` SSE frame carries only `event` / `source_agent` / `subscribers` and not payload fields, the harness adds a small `proposal_probe` agent that subscribes to `ProposalReady` and re-emits the field shape via `say` lines (`[probe] thread=… kind=… labels_count=… evidence_count=…` plus per-label and per-evidence detail lines); the tests parse those lines for assertions. Cases: single Finding → exactly one ProposalReady; two Findings on the same `thread_ts` 200ms apart → exactly one ProposalReady whose `evidence_refs` carries both domains (proves `reset quiet_window` debounce holds — confirmed in the trace by paired `timer_cancelled` / `timer_started` events on every fire); `propose_issue` kind → `suggested_labels = [clone-dev:plan, clone-dev:impl]` after CSV parse; `answer` kind → `suggested_labels = []`. **Out of scope:** distinct-thread-ID isolation test — the in-process harness lacks a wired `CorrelationDriver` + redb storage so `correlate on Finding.thread_ts mode: wake` cannot multi-instance under test (the existing `clone_dev_intake_tests.rs` shares the same limitation); production multi-instance behavior is exercised by the live smoke and the cross-process correlation tests under `tests/correlate_*_tests.rs`. Replacing `mastermind_intake`'s `on Finding` stitch-back with `on ProposalReady` is deferred to T10.1. Reading `[labels.routing]` suffixes from config rather than hardcoded vocab is also deferred — the agent's prompt embeds the fixed list today, which keeps the suffixes in lockstep with `label_router.forge` only by convention; a future iteration will lift them through the same `config.load_clone_dev` path that already serves T8.5. (#364)
- Stage-1 domain investigators for the clone-developer track (T9.2, #363). Three new specialists at `workflows/clone-dev/stage1/investigators/{code,ops,security}_investigator.forge` close the loop on T9.1's investigation route — each subscribes `InvestigationRequested where domain == "<self>"`, runs a narrow diagnostic via `reason for <domain>_investigate`, and emits `Finding(thread_ts, domain, summary, evidence[], confidence, suggested_action)` for `mastermind_intake` to stitch back into the originating Slack thread. The code investigator additionally calls `skill.github.list_issues` with the user's text as a `--search` filter to ground the Finding in real evidence; ops and security stay reason-only this iteration with placeholder allow-lists (`skill.host.*`, `skill.audit.*`) reserved for the day those skills land. Each investigator carries its own `if stuck for 3 turns → emit WardenEscalation(...) → escalate to investigators_ward` block. New `investigators_ward` in `workflows/clone-dev/main.forge` provides bounded supervision (`on stuck: escalate, self`, `on crash: restart, self`, `on timeout: restart, self`, `max_retries 3 per 1h`); the system's `use` block now registers all three investigators alongside the existing eleven core agents. Routing keys `code_investigate` and `security_investigate` join the existing `ops_investigate` in `workflows/dev-cycle/clone-dev.toml`'s `[llm.routing]` table (default to Sonnet, with `gpt-4o` fallback). New language feature: agent-level `allows` clause (`allows skill.github.*, skill.exec.ripgrep`) declares a per-agent skill capability allow-list; the new `allows_checker` pass walks every handler body and `stuck_policy` body, flagging any `skill.X.Y(...)` call outside the agent's declared patterns with a span-anchored error and a "add `allows skill.X.*` to permit it" help line. Pattern grammar is intentionally narrow: only suffix `.*` glob is supported (`skill.github.*` matches `skill.github.create_pr` but not `skill.github.foo.bar` — single-segment wildcard matches the flat capability namespace in `skills/<ns>/SKILL.md`); non-suffix wildcards are rejected at parse time, non-`skill.` prefixes are rejected by the checker. Empty allow-list (= clause absent) means unrestricted, so every existing agent in the repo continues to compile unchanged. Grammar adds `allows_clause` and `skill_pattern` rules in `grammar/forge.pest`; `AgentDecl` gains `allows: Vec<Spanned<String>>` (`src/ast.rs`); parser handles the new clause in `build_agent_decl` (`src/parser.rs`); checker pipeline adds Pass 10 in `src/checker/mod.rs`. Tests: 8 unit cases co-located in `src/checker/allows_checker.rs::tests` (glob match, deny unlisted skill, no-block-unrestricted, parse-time rejection of non-suffix glob, walker depth into nested if/for bodies, single-segment glob doesn't match deeper nesting, exact pattern match, non-skill prefix path); 5 new `tests/clone_dev_investigator_tests.rs` integration cases that drive each domain end-to-end via a fire-and-drain harness mirroring `tests/clone_dev_intake_tests.rs` (ops/security each emit a Finding, exclusive domain filter for both ops and security inbound, two ops fires each produce a Finding). The example validation manifest extends the existing clone-dev top-level assembly case with the three new investigator paths so `cargo test --test example_validation_tests` proves the merged program parses + checks green. **Out of scope:** end-to-end integration test of `code_investigator`'s `skill.github.list_issues` call (the agentic github skill needs in-process LLM tool-use mocking that would dwarf this slice's scope — verified manually via `forge serve`); per-domain correlation on `InvestigationRequested.thread_ts` (a `correlate on` block bypasses the `subscribe ... where` filter, so multi-turn correlation lands in a future iteration with its own correlation key); auto-emit of `WardenEscalation` from the warden runtime on `escalate` (each investigator emits the event itself today). (#363)
- Per-phase multi-provider LLM routing (T8.6, #361). The clone-developer track can now mix providers across phases — Anthropic for planning quality, OpenAI for implementation throughput, on-prem Ollama for ops investigation when data must stay inside the network — without per-call-site provider pinning. New trailing `for <phase>` clause on `reason "..."` and `classify ... into [...]` declares the routing key explicitly per call (`grammar/forge.pest::phase_clause`, `src/parser.rs::build_phase_clause`); a new `phase_ident` rule admits names that collide with reserved keywords (`classify`, `plan`) since the position after `for` is unambiguous. AST gains `ReasonExpr { prompt, phase: Option<Spanned<String>> }` (replacing the previous bare `Box<Spanned<Expr>>`) and `ClassifyExpr.phase`; the executor at `src/runtime/executor.rs:Reason/Classify` reads the phase from the AST, populates the new `CapabilityHint.phase` field instead of the hardcoded `QualityTier::{Balanced, Fast}`, and threads it onto `LLMResponseInfo` so trace events carry the routing context. `ProviderRegistry.routing` is no longer dead-code: it stores a phase → ordered provider chain (`HashMap<String, Vec<String>>`) and is consulted by a new `choose_chain(hint)` method whose four-step resolution order is explicit-pin → phase-keyed chain → capability-best → default; `try_chain` walks chain entries in order and each entry delegates to the existing per-provider `try_with_fallback` linked-list, so the new chain composes with already-shipping `[providers.X].fallback` config without touching it. `CloneDevConfig` (`src/runtime/clone_dev_config.rs`) replaces the fixed `LlmRouting { fast, balanced, high }` struct with a free-form `[llm.routing]` table parsed as `toml::value::Table` plus an optional `[llm.routing.fallback]` sub-table for per-phase chains; new `routing(phase) -> Vec<String>` accessor returns `[primary, ...fallback]` (deduplicated), and `routing_table()` materializes every configured phase for bulk overlay. The legacy `fast`/`balanced`/`high` keys still resolve via the same map, so already-shipped T8.2 (#357) configs keep working unchanged. Startup overlay: when `$FORGE_CLONEDEV_CONFIG=<path>` is set, `ProviderRegistry::from_config` loads the resolved `CloneDevConfig` and replaces its routing table with `cfg.routing_table()` — no caller-side plumbing needed across the ~15 sites that build a registry. Cost telemetry: new `phase: Option<&str>` field on `LLMResponseInfo` flows into the `llm_response` JSON event; `cost_aggregator` adds two slices `by_phase: HashMap<String, OpStats>` and `by_phase_provider: HashMap<(String, String), OpStats>` (the latter surfaces realistically when a chain falls through — e.g. `plan` ran 80% on `sonnet` and 20% on `gpt-4o` after a fallback episode); both serialize into the snapshot at `/__forge/inspect/costs`. Observer dashboard gains a "By Phase × Provider" card (`examples/observer/static/index.html` + `examples/observer/static/js/costs.js`) that renders rows live from SSE `llm_response` events when `phase` is present; bare `reason`/`classify` calls still record totals but skip the phase slices, leaving them honestly empty rather than mis-attributing untagged calls. Workflow configs updated: `workflows/clone-dev/forge.config.toml` declares three providers covering the cloud/local mix (Anthropic Sonnet 4.6, OpenAI GPT-4o, local Ollama) using the canonical `type`/`model` schema (the file previously used wrong `kind`/`default_model` keys); `workflows/dev-cycle/clone-dev.toml` gains the demonstrative `[llm.routing]` block with `plan = "sonnet"`, `implement = "gpt-4o"`, `ops_investigate = "ollama-local"` plus a `[llm.routing.fallback]` table; `clone-dev.toml.example` documents the full schema with the five canonical phase keys. Every `reason`/`classify` call-site in the clone-developer topology is annotated with `for <phase>`: 1 in `workflows/clone-dev/shared/mastermind.forge` (classify), 5 in `workflows/dev-cycle.forge` (1 plan, 1 implement, 3 review/changelog/PR), 9 in `workflows/dev-cycle/agents.forge` (planner/implementer/tester/reviewer/release_manager prompts + lessons), 3 in `examples/agents/clone-dev-skeleton/main.forge`. Tests: 5 new `provider_registry` cases (phase dispatches to configured provider, chain falls through on failure, unknown phase falls back to default, chain referencing unknown provider errors, explicit pin wins over phase) + 1 startup overlay test that builds a registry against `$FORGE_CLONEDEV_CONFIG` and asserts the chain shape; 6 new `clone_dev_config` cases (phase-keyed round-trip, back-compat with fast/balanced/high, chain-with-fallback resolution, unknown-phase empty chain, full table emission, malformed-entry skipping); 3 new cost_aggregator cases (`by_phase` populates with phase, stays empty without, splits across providers when chain falls through); 2 new parser cases (reason/classify with phase clause covering keyword collisions); 1 new integration test (`tests/clone_dev_routing_tests.rs`) drives a small `.forge` program through the full executor with three named MockProviders and asserts the DoD bullets — distinct providers per phase end-to-end via tracer events, plus the fallback chain attributes cost to whichever provider actually served. **Out of scope:** activating the existing dead-code `[llm.routing]` field in plain `forge.config.toml` (only clone-dev's overlay activates phase routing for now); cost-based routing (cheapest-that-satisfies); FORGE-side surfacing of the full phase routing table into agent memory (the executor consults the registry directly per call). (#361)
- Config-driven dev-cycle workdir / branch / commit templates (T8.5, #360). `workflows/dev-cycle/agents.forge` no longer hardcodes the three things that must vary per-org and per-repo: the workdir root, the branch prefix, and the commit message templates (plus the iteration cap and the auto-approve flag). Each agent (planner, implementer, reviewer) loads `CloneDevConfig` on `start` via the existing `config.load_clone_dev` intrinsic (T8.2, #357) and consults `repo_config_for(cfg, repo_slug)` to resolve per-repo overrides — same fallback shape T8.4 used for the knowledge store. The implementer freezes a `{repo_cfg.workdir_root}/{repo_slug}/{issue_id}-{short_id}` workdir on `PlanApproved` and propagates it to the tester and reviewer via new `workdir: Text` fields on `ImplementationReady` and `AcceptanceMet`, so two concurrent invocations sharing a `repo_slug`/`issue_id` (rerun, retry, parallel) can never collide on disk. Commit templates render at runtime through a new `render_commit_message(template, issue_id, title, body, iteration)` pure helper that walks the four supported placeholders (`{issue_id}`, `{title}`, `{body}`, `{iteration}`) via `text.replace` — required because FORGE's `{var}` interpolation is parse-time only, so a string loaded from TOML is otherwise inert. Six new fields on `DefaultsSection` / `RepoOverride` / `CloneDevConfig` / `ResolvedRepo` (`workdir_root`, `branch_prefix`, `commit_template`, `fix_commit_template`, `max_iterations`, `auto_approve`) carry the new knobs; the Rust loader falls back through built-in constants (`/tmp/forge-workdir`, `clone-dev`, `feat({issue_id}): implement per plan`, `fix({issue_id}): iteration {iteration}`, `3`, `false`) so pre-T8.5 TOML files keep working unchanged. Mirror `RepoConfig`/`CloneDevConfig` extensions land in `workflows/clone-dev/shared/types.forge` with corresponding `repo_config_for` defaults. Two new runtime intrinsics ride along — small enough to land in this PR per the #380 precedent: `text.replace(s, find, replacement) -> Text` (registered in `src/resolver.rs` adjacent to `text.to_number`, dispatched in `src/runtime/executor.rs`) is the runtime-side substitution helper; `text.short_id() -> Text` returns the 8-char lowercase hex prefix of a v4 UUID for the workdir collision suffix. A grammar extension adds `\{` and `\}` template escapes (`grammar/forge.pest::template_escape` + `src/parser.rs::decode_template_escape`) so workflow code can pass the literal `"{issue_id}"` placeholder string to `text.replace` without the parser eating it as interpolation — minimal, backward-compatible (no existing source uses `\{`/`\}`). New `bool_to_decision(enabled: Bool) -> Text` pure helper keeps `memory.auto_decision` Text-shaped for downstream observers (debug logs, knowledge-store rows) while letting the config carry the underlying Bool. `branch_name(prefix, issue_id)` signature changes from `branch_name(issue_id)` — the old single-arg form was only called from the planner. New `workflows/dev-cycle/clone-dev.toml` fixture documents the standalone-runner config; production tenants override via `FORGE_CLONEDEV_CONFIG` (the same env-var contract T8.2 set). Tests: 5 new `clone_dev_config` unit cases (`defaults_templating_uses_built_in_constants_when_absent`, `defaults_templating_honors_authored_values`, `per_repo_templating_overrides_defaults`, `per_repo_inherits_built_in_when_defaults_section_absent`, `to_forge_record_emits_templating_fields` — covering the merge ladder + FORGE-record emission); 7 new `tests/text_primitives_tests.rs` cases pinning boundary acceptance + runtime semantics for both intrinsics (substitution, empty-needle no-op, chained template render, hex shape, distinct-on-repeat); 4 new `tests/dev_cycle_workdir_isolation_tests.rs` cases that exercise the DoD bullet 9 — same `issue_id` + different `repo_slug` resolves to distinct paths, per-repo `workdir_root` overrides isolate at root level, same-repo retries diverge via `short_id`, and an end-to-end disk test that creates both candidate dirs and confirms they coexist without collision. The dev-cycle-lesson-smoke and dev-cycle-mastery-smoke examples deliberately stay untouched: they declare their own simplified inline agents to test the learning loop only and don't share code with `agents.forge`, so the new config plumbing isn't reachable from them and the existing examples-validation gate stays green. (#360)

### Fixed
- Dev-cycle implementer apply/commit failure handling (#405). Failed generated shell now exits the handler before commit/push, no-op staged diffs are treated as blocking failures, and `ImplementationReady` is only emitted after a real commit/push succeeds.
- Per-repo `knowledge_store` scoping (T8.4, #359). Pre-fix, every dev-cycle agent declared `knowledge store: ".forge-knowledge/pr-history"` regardless of repo, so all repos shared one `knowledge.json` file and the reviewer's bare `recall` returned PR-decision lessons from any repo the org had ever processed — a correctness bug, not just tidiness, the moment one process serves multiple repos. Runtime side ships now: `KnowledgeStore::new_scoped(root, project_id, max_entries, retention_days)` resolves persistence to `{root}/{project_id}/knowledge.json` when `project_id` is `Some`, keeps the legacy `{root}/knowledge.json` layout when `None` (the existing 3-arg `new()` is preserved as a thin wrapper, so all ~30 callers stay unchanged); `KnowledgeEntry` gains a `project_id: Option<String>` field with `#[serde(default)]` so existing JSON files deserialize without migration; `add_entry` stamps the store's scope onto every entry written through the learn API while `merge_imported` preserves import provenance; `recall` filters out entries whose `project_id` doesn't match the store's scope as a defence-in-depth layer over path-isolation (handles `merge_imported` contamination and hand-edited JSON). Grammar adds an optional `project_id: <expr>` clause to the `knowledge store:` block (`grammar/forge.pest::knowledge_project_id`); `KnowledgeDecl` gains `project_id: Option<Spanned<Expr>>`; the parser, AST, `extract_knowledge_config` (now a `KnowledgeConfig` struct to keep clippy happy), `agent.rs` runtime path, and `build.rs` server-binary generator all thread the value through — only literal `Text` values resolve at config-extraction time, leaving identifier expressions like `memory.repo_slug` unresolved for T8.5's per-event resolution path. Scoped opens that find a legacy `{root}/knowledge.json` alongside emit a one-line `eprintln!` migration hint pointing at the documented manual `mv`; no auto-migration since legacy files may carry entries from multiple repos. `agents.forge` declarations are deliberately untouched in this PR (T8.5's job, per the issue's "lands alongside T8.5's parameterization" note). Eight new tests pin the user-visible properties: two-projects-isolated end-to-end, scoped writes use `{root}/{pid}/` subdirectory, `None` keeps legacy layout, recall drops mismatched-project entries even when contaminated via `merge_imported`, and the parser accepts both literal and member-access `project_id:` expressions. **Migration:** existing stores at `.forge-knowledge/<root>/knowledge.json` are not seen by scoped agents until manually moved: `mkdir -p .forge-knowledge/<root>/<owner-slug-name> && mv .forge-knowledge/<root>/knowledge.json .forge-knowledge/<root>/<owner-slug-name>/knowledge.json`. Legacy entries that mix multiple repos cannot be losslessly auto-attributed; pick a default org or rebuild the store. (#359)

### Added
- Stage-2 deterministic label routing for the clone-developer assembly (T8.3, #358). New `workflows/clone-dev/stage2/label_router.forge` is a pure FORGE task that takes a GitHub-issue label list plus a typed `LabelRouting` (namespace + parallel suffix→target arrays + triage_target) and returns a `RoutingDecision` — zero LLM calls, zero skill calls, p99 well under the 5ms acceptance budget. The mastermind's `on GithubIssueOpened` handler now extends to a `labels: Text[]` parameter, calls the router, emits a new `TaskRouted(task_id, specialist, repo, issue_id, outcome, matched_suffix, diagnostic)` event, and gates the existing `CloneDevInbound` fan-out on `decision.outcome == "routed"` so the LLM-classification path runs only for direct API or Slack inbound. Routing rules (in priority order): zero `<namespace>:*` labels → `triage_specialist` (`no_clonedev_label`), >1 such labels → `triage_specialist` (`multi_clonedev_labels`), suffix mapped in `[labels.routing]` → that specialist (`ok`), unmapped suffix → `triage_specialist` (`unknown_suffix:{suffix}`). Suffix→target is config-driven via `clone-dev.toml` `[labels.routing]` (e.g. `plan = "planner"`, `impl = "implementer"`, ..., `ops = "release_manager"`); adding a new specialist is a one-line config change with no FORGE code edit. New `triage_specialist` stub agent (`workflows/clone-dev/stage2/triage_specialist.forge`) subscribes `TaskRouted where specialist == "triage_specialist"`, logs the diagnostic, and posts a `:mag: clone-dev triage needed for ...` message via the existing slack_adapter — no LLM, no skills. The Rust loader (`src/runtime/clone_dev_config.rs`) gains `LabelsSection.namespace`/`triage_target`/`routing` (BTreeMap → deterministic order), `CloneDevConfig.label_routing_namespace`/`label_routing_suffixes`/`label_routing_targets`/`label_routing_triage_target` flat sibling fields (FORGE record-of-record is untested today per `types.forge:154–158`, so suffix/target are parallel `Text[]` arrays the pure task rebuilds into a typed `LabelRouting` via `label_routing_of(cfg)`), and a back-compat default of `"triage_specialist"` for older TOML files lacking the new keys. `RoutingDecision.diagnostic` and `TaskRouted.diagnostic` use the name `diagnostic` rather than `reason` because `reason` is the FORGE LLM-call keyword. Field comments inside `type` / `event` blocks are not yet supported by the parser, so explanatory comments live above each declaration. `org_warden manages [...]` adds `triage_specialist` (10 agents total, was 9). New `clone-dev.toml.example` `[labels]` block documents the namespace + per-suffix mapping with inline comments. Webhook fixture-shape note: real GitHub `issues.opened` payloads carry `labels: [{name, color, ...}]`, but the integration test posts pre-flattened `{labels: ["clone-dev:impl"]}` — the JSON-array-of-objects → `Text[]` projection in `json_value_to_confident` is a separate runtime change tracked as a follow-up. The mastermind handler header carries this divergence as a code comment so future readers find it. Tests: 14 `clone_dev_config` unit tests (3 new — namespace/suffix/target round-trip, default `triage_target`, `to_forge_record` field shape), 6 `tests/label_router_unit_tests.rs` table-driven cases composing `label_router.forge` with a tiny harness fixture and asserting on `say` outputs across all 10 DoD scenarios (6 mapped suffixes + unlabeled + double-label + non-namespace + unknown suffix), 3 `tests/label_router_integration_tests.rs` end-to-end cases that stand up the full `executor + EventBus + SystemRuntime + Tracer` topology a la `forge serve`, fire a `GithubIssueOpened` through an endpoint, drain the SSE broadcast for ~1.5s, and assert the resulting `TaskRouted` event_emit frame is present plus a co-emitted `say` frame carries the routing fields (SSE event_emit frames carry only event-name + source_agent + subscribers per `src/tracer.rs:258`, not field values). Performance: `tests/label_router_unit_tests.rs::label_router_p99_under_5ms` is gated behind `FORGE_RUN_PERF=1` to keep the standard test suite quiet; full 1000-iteration timing harness available on demand. `examples/validation.toml`'s clone-dev case extends to include both new `stage2/*.forge` files. (#358)
- `file.read`, `toml.parse`, `json.parse` language primitives (#380): pure-FORGE config loaders no longer require a per-use-case Rust intrinsic. `file.read(path) -> Text` is server-boundary-only (`src/checker/boundary_checker.rs`); `toml.parse(text, "TypeName")` and `json.parse(text, "TypeName")` are schema-driven — the second arg names a user-declared `type` and the runtime coerces each document field against the declared schema via a new `TypeRegistry` built from `Program.items` at `TaskExecutor::new` (`src/runtime/type_registry.rs`). The generic coercer lives in `src/runtime/structured_parse.rs` and handles scalars, arrays, and nested `Named(type)` fields recursively through the same registry. Errors (missing file / parse failure / shape mismatch / unknown type) surface as zero-confidence `ConfidentValue`s carrying descriptive text — two new constructors `from_io_error` / `from_parse_error` in `src/runtime/confidence.rs` match the `from_skill_error` pattern landed in #375 so `when sure / else` routes failure without crashing the handler. The checker refines `toml.parse` / `json.parse` return type from `Named("<dynamic>")` to `Named(literal)` when the second arg is a string literal. New `examples/basics/structured_config.forge` + `.toml` demonstrate the happy path and error path end-to-end. 27 tests: 14 unit (registry + coercer scalars, arrays, nested records, default fill, shape errors, unknown types, JSON null-as-default) + 13 integration (`tests/file_primitive_tests.rs`: boundary acceptance/rejection, runtime read + missing file, toml/json happy paths, missing field → default, wrong shape, unknown type, invalid syntax, nested record). Out of scope for this MVP and retained as follow-ups: dynamic-key `Map[Text, T]` type (clone-dev's `[repos."<owner>/<name>"]` still requires the Rust `config.load_clone_dev` escape hatch until that lands), ascription-driven schema (`x: T = toml.parse(s)`), and the stretch primitives `file.write` / `file.exists` / `file.canonicalize` (#380)
- Orchestration cockpit Observer tab (T7): new `Cockpit` tab in `examples/observer/static/` aggregates three clone-developer operator surfaces into one view. **Pipeline** renders a six-column Kanban (planning → implementing → testing → reviewing → pr_ready → merged) whose cards are derived client-side from each dev-cycle specialist's `memory.issue_id` + `lifecycle_state` — no new runtime APIs, matching the issue's "built on existing SSE + inspect infra" stance. Multiple specialists holding the same `issue_id` resolve to the furthest-along stage; the release_manager's `last_merged` field populates the merged column. **Decision Queue** surfaces every agent whose `lifecycle_state` begins with `awaiting_` (currently the reviewer's `awaiting_approval`, extensible to future approval gates) with PR/Slack links pulled from memory. **Agent Activity** strip renders one pill per running agent with live state (active / idle / waiting / degraded), where degraded is read from the existing `/__forge/inspect/wardens` `degraded_agents` list — operators now see warden health without drilling into the Tree tab. New `examples/observer/static/js/cockpit.js` (~380 lines) follows the `taskdag.js` pattern: `ForgeEvents.onEvent` listener refreshes on `HandlerCompleted` for the 12 pipeline/decision-transition handlers (`IssueAssigned`/`PlanApproved`/`ImplementationReady`/`TestsFailed`/`AcceptanceMet`/`PRReady`/`PRMerged`/`TaskCompleted`/`ApprovalResponse`/`ClonedevTaskInbound`/`TaskRouted`/`TaskBlocked`) with a 2s polling fallback (meets DoD "within 2s of change") that covers dropped tracer frames. Post-reload state rebuilds from the circular 5000-event `ForgeEvents` buffer so agent-activity timestamps survive tab switches. Reuses the `ConfidentValue` unwrap helper from `taskdag.js` for memory-field extraction — kept as a local copy to preserve the self-contained module pattern used throughout the Observer SPA. `examples/observer/static/index.html` gains one `<button id="tab-cockpit">` between Topology and Task DAG plus a three-section `<div id="view-cockpit">` (one full-width pipeline card on top, decisions + agents in a 1:1 grid below). `observer.js` registers `ForgeCockpit` alongside existing view modules in `initViews`/`clearViews`/`activateTab`. `observer.css` appends ~150 lines of cockpit-scoped styles (Kanban columns, status-colored card left-borders — green done / amber waiting, warden-degraded red pills) behind the existing DaisyUI theme tokens so light/dark mode work without further changes. `examples/observer/README.md` gains a Cockpit section under Views. No changes to `src/runtime/http_server.rs`, event taxonomy, tracer, or any crate code — the dependency on mastermind's `task_graph` memory (T4.1 #299) and the dev-cycle specialists' `lifecycle_state` is via already-public introspection endpoints. If post-reload resync under ≥2 concurrent tasks proves clunky, a `/__forge/inspect/dev_cycle_status` endpoint will land as a follow-up. Activity-strip "last seen" timestamps use `Date.now()` at receive-time rather than the tracer's `evt.ts_ms` (which is relative to tracer start per `src/tracer.rs:80-82`, not wall-clock) — early Playwright smoke caught a bug where the difference rendered as `493544h ago`. Live-verified end-to-end against a real dev-cycle workflow with `skill.slack` + Claude Haiku: task card transitioned Planning → Implementing → Reviewing within ~80s, Observer screenshots captured at each stage. Smoke surfaced one defect in the dev-cycle workflow itself — the reviewer's `AcceptanceMet` handler crashes when `skill.github.check_ci` returns `success: false` instead of gracefully falling through the `else` branch — filed as #375 (#308)
- `CrossProjectRequested` event + `skill.github.create_labeled_issue` capability (T4.2 cross-project handoff **outgoing half**, finishes #300): together with #335 (return path) this closes the full round trip — a specialist in repo A emits `CrossProjectRequested(source_task_id, target_repo, description, labels)`, repo A's mastermind opens a labeled issue over in B via the new deterministic skill, records a `TaskBlocked` edge, and the existing T4.1 (#299) `on TaskCompleted` handler unblocks the originating task once #335's webhook delivers `TaskCompleted`. New `create_labeled_issue(repo, title, body, labels_csv) -> Text` capability in `skills/github/SKILL.md` is the deterministic sibling of the LLM-mediated `create_issue`: its `command` executor (`[gh, issue, create, -R, "{repo}", --title, "{title}", --body, "{body}", --label, "{labels_csv}"]`) pipes the label CSV to `gh --label` as a single argv element via `tokio::process::Command::args`, so commas cross the process boundary without any shell interpolation — a unit test in `src/runtime/skill_executor.rs` pins the round trip, asserting the CSV `clone-dev,from:T7,blocks:T7,area:auth` lands as one element of the expanded argv. Mastermind handler in `examples/agents/clone-dev-skeleton/main.forge` prepends a composite label prefix (`clone-dev,from:{source_task_id},blocks:{source_task_id}`) to the caller's labels before the skill call, so the target repo's `dev_cycle` routes on `clone-dev` via T1.1 inbound label routing and the return-path webhook (#335) has enough information in the issue labels to correlate on merge. Grammar stays unchanged: the event is declared in user `.forge` code alongside the existing `TaskBlocked`/`TaskCompleted`/`UnblockTask`/`CycleDetected` (#299) events. Four new resolver tests in `tests/skill_integration_tests.rs` pin the loader shape (4 Text inputs, command executor, params ordered `repo,title,body,labels_csv`), valid 4-arg call, `ArgumentCountMismatch(4, 3)` rejection, and `ArgumentTypeMismatch(Text, Number)` rejection — matching the fixed-arity invariant at `src/resolver.rs:29-36`. Three new parser/checker tests in `tests/agent_tests.rs` assert the skeleton declares the event, the mastermind subscribes + handles it, and a minimal self-contained program (event decl + handler + emit) checks green when the capability signature is registered via `CheckContext::with_skills`. New `/cross_project_requested` smoke endpoint on the skeleton makes the outgoing leg drivable over HTTP for live verification. New `examples/agents/cross-project-bridge/tests/round_trip.sh` boots the real skeleton from its own project dir, stubs `gh` via a `$PATH` shim that logs argv to `gh-calls.log`, POSTs to `/cross_project_requested` with a 4-label CSV, and asserts (a) stubbed `gh` received the composite label CSV intact as one argv element, (b) the target repo landed in argv, (c) the Observer SSE feed shows `CrossProjectRequested → skill_call(github.create_labeled_issue) → say → TaskBlocked` in order — artifact `round_trip_timeline.ndjson` captures the live trace for review. Bridge `README.md` gains a "Full round-trip (#354 + #335)" section describing the complete six-step loop. `docs/forge-reference.md` §21 gains a side-by-side table comparing `create_issue` (LLM-mediated, flexible) vs `create_labeled_issue` (deterministic, label-routing use cases) and documents the CSV-through-argv safety property. No grammar change, no AST change, no scheduler dependency — the issue's "can ship independently once #335 lands" claim is preserved (#354)
- `WebhookDriver` (T4.2 cross-project handoff, closes #300): third driver plugged into `WakeService` after `CronDriver` (#332, tick-driven) and `CorrelationDriver` (#334/#350, event-driven). Inbound HTTP webhooks carrying an HMAC-verified payload wake a declared agent trigger and emit a typed event on the bus — turning GitHub's PR-merged webhook into a direct wake of the waiting mastermind (no polling). New grammar: `webhook TRIGGER_NAME` block inside an agent with `mode:` + `emit:` options, mirroring `correlate_block` (grammar/forge.pest). AST adds `WebhookField { name, mode, emit, duplicates }` on `AgentDecl.webhooks`; parser stays liberal (parser tests: `tests/webhook_parser_tests.rs`, 5 golden ASTs). New `webhook_checker` pass (`src/checker/webhook_checker.rs`, 8 tests covering every `CheckError` variant) enforces: `mode:` + `emit:` are both required, emitted event is declared at top level, `mode: wake` requires a matching `on <Event>` handler, no duplicate trigger names per agent, no duplicate options. New redb table `FORGE_WAKE_SECRETS` (key: `"{agent}:{trigger}"`, value: hex-encoded 32 random bytes) with `upsert_wake_secret`, `lookup_wake_secret`, `list_wake_triggers` (returns identifiers only — never secret material), and `delete_wake_secret`; 6 new atomicity + persist-across-reopen tests in `src/runtime/storage.rs`. New `src/runtime/webhook_driver.rs` holds the static registry keyed by `(agent, trigger)`; `build_from_program` walks declared blocks (6 unit tests covering hit/miss/multi-agent isolation). New `POST /wake/{agent_name}/{trigger_name}` route on the HTTP server: (1) rate-limit check via a hand-rolled per-key token bucket (`src/runtime/webhook_rate_limiter.rs`, 10 rps / burst 20 default, 4 unit tests); (2) raw body read — never parsed before HMAC verify; (3) secret lookup → 404 if missing; (4) constant-time HMAC-SHA256 verify via the existing `verify_hmac_signature` helper (reuses `sha2`/`hmac`/`subtle` — no new crypto deps); (5) driver lookup → 404 if unregistered; (6) for `mode: wake`, awaits `AgentLifecycle::rehydrate_or_spawn` **before** bus publish so the rehydrated specialist is subscribed when the event fans out (reuses #333's ordering guarantee); (7) publishes the declared event with body-derived `ConfidentValue` fields; (8) returns 202 Accepted. Four tracer events (`webhook_received`, `webhook_rejected_signature`, `webhook_rejected_unknown`, `webhook_rate_limited`) flow to `/__forge/events` and carry identifiers but **never** secret material or signature bytes — grep the codebase confirms no path logs raw secrets. `SystemRuntime::build_webhook_driver` constructs the driver; `SystemRuntime::ensure_lifecycle` is shared with the correlate path so both drivers rehydrate into one `InstanceRegistry`. New `forge wake` CLI subcommand with four actions: `register --agent N --trigger T` (reads secret from stdin, refuses to overwrite without `--force`), `rotate` (generates 32 fresh random bytes via `getrandom`, upserts, prints hex exactly once to stdout with a `stderr` warning "store this now — it will not be shown again"), `list` (prints `agent:trigger` pairs — never secrets), `delete`. 5 CLI tests (`tests/wake_cli_tests.rs`) pin the round-trip, rotation non-determinism (64-char hex), and secret-omission-from-list invariants. 6 integration tests (`tests/webhook_integration_tests.rs`) spin up a real axum server on a random TCP port and exercise: valid HMAC → 202 + `webhook_received` trace (with secret-absent assertion), tampered body → 401 + `webhook_rejected_signature`, unregistered secret → 404, unknown `(agent, trigger)` → 404, rate-limit burst → 429, missing signature header → 401. New `examples/agents/cross-project-bridge/` reference example: `main.forge` declares `webhook pr_merged mode: wake emit: PrMerged` on a mastermind agent; `webhooks/github-pr-merged.yml` is a drop-in GitHub Actions workflow that signs the JSON body and POSTs on `pull_request.closed`; `tests/e2e.sh` boots `forge serve`, rotates a secret, and asserts both the happy-path 202 and the tampered-body 401 with Observer-SSE verification; `README.md` walks through the local round-trip and GitHub wiring. Registered in `examples/validation.toml`. Public `ForgeServer::build_router` exposed for integration tests. Builds on #332 (`WakeService`), #333/#344 (`mode: wake` + rehydration), #350 (correlate driver + shared-lifecycle pattern). Unblocks the clone-developer track's cross-project handoff (T4.2 / #292) — return-path half; the outgoing `CrossProjectRequested` + `skill.github.create_labeled_issue` half ships as a sibling per #300's closing comment (#335)
- Observer schedule lane + wake introspection endpoint (T4 operator surface): the eight wake-family tracer events (`schedule_fired`, `schedule_skipped_concurrent`, `schedule_skipped_budget`, `schedule_errored`, `schedule_claim_lost`, `schedule_rehydrated`, `session_rehydrate_failed`, plus the new `webhook_received`) now have a home across four surfaces — honesty (Principle I) demands that the transactional-claim and budget-gate guarantees from #332/#333 be visible to operators, not just emitted. New `GET /__forge/inspect/schedules` endpoint (`src/runtime/http_server.rs`) unions every declared `schedule`/`correlate` block from the program AST with live `ScheduleState` rows from the redb `FORGE_SCHEDULES` table — declared-but-unfired schedules appear with `last_status: "not_registered"`, and webhook endpoints are listed with a `signed: bool` flag that never leaks the HMAC secret itself. Two new storage helpers back the endpoint: `ForgeStorage::list_all_schedules` (iterates the schedule table and splits keys on `:` into `(agent, schedule, state)` triples) and `ForgeStorage::list_all_correlations` (aggregates `(agent, field)` into value counts — values themselves deliberately stay off the wire since they can be sensitive thread/user IDs). New `Tracer::webhook_received(endpoint, signature_valid, body_bytes)` closes the wake-family surface: `handle_webhook` now emits the event at the top of the handler with `signature_valid: Some(true)/Some(false)/None` capturing the HMAC outcome (or its absence) regardless of downstream accept/reject — an arrived-but-rejected webhook is still observable traffic. New `forge agent-inspect <file> [--agent <name>]` CLI subcommand (`src/main.rs`) prints the static-declaration view of an agent's wake surface (schedules with `when`/`mode`/`emit`, correlations, file-level webhook endpoints) — complementary to the live view via the HTTP endpoint; use it when reviewing a `.forge` file without starting a server. Cost aggregator gains three fields (`by_schedule` keyed on `(agent, schedule)` populated only when an LLM event carries `schedule_name` — stays empty rather than mis-attributing, plus `budget_gate_skips` and `concurrent_skips` counters driven directly by tracer events); the cost SSE listener now also consumes `schedule_skipped_budget` / `schedule_skipped_concurrent` events, making the "saved by budget gate" tally accurate without upstream plumbing. Observer SPA extends the existing category-lane timeline rather than re-architecting it per-agent: new `webhook` category with a 🪝 glyph, `EVENT_GLYPHS` map (⏰ fired, ⏸ concurrent, 💰 budget, ❌ errored, ⚠ claim-lost, 💤 rehydrated, 🪝 webhook, 🎯 correlation-hit) rendered as `<text>` overlays on the tick rects, and tooltips that show `scheduled_time → wall_time` with the ms delta when present. New dedicated `Schedules` tab (`examples/observer/static/js/schedules.js`) lists every `(agent, schedule)` with a live 1s-tick countdown on `next_run_at_ms - now`, auto-refreshes on any `schedule_*`/`webhook_received`/`correlation_*` SSE event, and shows webhooks + declared/live correlations in a right-hand panel. Costs tab gains two tables (By Schedule + Saved by budget gate) hydrated from both the initial `/inspect/costs` snapshot and live SSE deltas. New wiki page `examples/wiki/content/observer/schedules.md` documents the endpoint reference, the CLI, the timeline glyphs, the Schedules tab, and the cost-attribution rules. Three minor runtime-naming divergences from the issue text (the tracer emits `schedule_rehydrated` + `session_rehydrate_failed` rather than a single `session_rehydrated`; the current timeline uses category lanes rather than per-agent rows; `by_schedule` LLM cost attribution is plumbed but gated on upstream `schedule_name` threading which lands as a follow-up) are called out explicitly in the PR description rather than papered over. Nine new tests (3 storage `list_all_*` helpers, 3 `inspect/schedules` endpoint scenarios covering declared-only / live-state-merge / secret-leakage, 3 webhook tracer emissions covering `Some(true)`/`Some(false)`/`None`, 3 cost aggregator `by_schedule` + skip-counter unit tests). End-to-end smoke confirmed: `curl /__forge/inspect/schedules` returns the full shape on a wake-heavy fixture, and `forge agent-inspect workflows/forge-sensei/server/agent.forge` shows `schedule mastery_review  when: daily 09:00  mode: spawn` (#336)
- `CorrelationDriver` (T4.4 Slack-thread continuity): peer driver to `CronDriver`, routes inbound events carrying a persisted correlation key back to the specialist session that originally handled them — closing the "every Slack reply spawns a fresh task" gap. New grammar: `correlate on Event.field` block inside an agent, mirroring `schedule_block` (issue #331). AST adds `CorrelateField { event_type, field_name, mode, emit, duplicates }` on `AgentDecl.correlates`; parser stays liberal (parser tests: `tests/correlate_parser_tests.rs`, 4 golden ASTs). New `correlate_checker` pass (`src/checker/correlate_checker.rs`, 11 tests covering every `CheckError` variant) enforces: referenced event is declared, field exists on the event and is `Text`-typed, agent declares a matching `memory persistent` field (correlation state must survive session teardown — Principle I), `mode:` is required, `mode: wake` requires `emit:` or a paired `on <Event>` handler, no duplicate `(event, field)` pairs, no duplicate options. New redb table `FORGE_CORRELATIONS` (key: `"{agent}:{field}:{value}"`, value: target alias) with `upsert_correlation`, `lookup_correlation`, and — load-bearingly — `store_memory_with_correlations` which writes the memory blob and all derived correlation rows in a single write transaction. The post-handler persistence path in `src/runtime/agent.rs` uses this atomic primitive when the agent declares any correlate block: external events can never route into a session whose memory isn't yet on disk. New `src/runtime/correlation_driver.rs` is event-driven (not tick-driven); `CorrelationDriver::match_event(&payload)` consults the in-memory registry and the redb table to return an optional `CorrelationHit { target_alias, mode, emit, ... }`. Wired into `TaskExecutor::emit_precomputed` via `with_correlation(driver, lifecycle)` — on hit, `AgentLifecycle::rehydrate_or_spawn` (#333) runs before the bus publish so the rehydrated specialist is already subscribed when the event fans out (Principle I: handlers never see empty state). Three new tracer events — `correlation_hit`, `correlation_miss`, `correlation_registered` — make routing observable in the Observer timeline and replayable under `RecordedClock`. `SystemRuntime::ensure_lifecycle` lazily builds a shared `AgentLifecycle` so the `start()` dispatch path and the serving executor share one `InstanceRegistry` (rehydrations from either path coalesce into the same instance); `SystemRuntime::build_correlation_driver` constructs the driver from declared correlate blocks. 15 new tests (4 parser, 11 checker) + 5 driver unit tests + 4 storage atomicity tests + 3 integration tests covering hit-routes-to-rehydrated-session, miss-falls-through-without-rehydration, and atomic memory+correlation write. New `examples/basics/correlate.forge` reference example registered in `examples/validation.toml`. Unblocks the clone-developer track's Slack-thread task continuity (T4.4 / #292) (#334)
- `WakeService` `mode: wake` + session rehydration (T4 prerequisite): new `src/runtime/agent_lifecycle.rs` exposes `AgentLifecycle::rehydrate_or_spawn(alias)`, which reuses the live `AgentProcess` if one is registered and otherwise spawns a fresh one — restoring `memory persistent` from redb (`agent:{name}:memory`) and attaching a bus subscription BEFORE returning. `WakeService::with_lifecycle` wires the helper into the dispatcher so `schedule ... mode: wake` now routes through `dispatch_wake`: it emits `schedule_rehydrated { memory_keys_restored }` before publishing the `emit:` event (falling back to `{schedule_name}.tick` when no `emit:` is declared). Tracer ordering is load-bearing for replay — `schedule_fired → schedule_rehydrated → event_delivered` is asserted in a new `RecordedClock` test mirroring the #332 writer/replay pattern. When no lifecycle is wired, wake fires degrade cleanly: `session_rehydrate_failed` is traced and the fire is counted as `NoSubscribers`. Five new integration tests cover memory-keys-in-tracer, `.tick` fallback, lifecycle-missing failure, instance reuse across fires, and wake-mode replay determinism. New `schedule` Observer timeline category (`examples/observer/static/js/timeline.js`) covers `schedule_fired`, `schedule_rehydrated`, `schedule_skipped_*`, `schedule_errored`, `schedule_claim_lost`, and `session_rehydrate_failed` — the #332 events were previously unmapped, so this catches both issues. New `examples/agents/wake-rehydration-smoke/` reference example registered in `examples/validation.toml`. Unblocks #334 (CorrelationDriver / T4.4 Slack-thread continuity) and #335 (WebhookDriver / T4.2 cross-project handoff) — both reuse `AgentLifecycle::rehydrate_or_spawn` (#333)
- Derived-surface drift automation (issue #229, continuous): two-layer mechanism to keep `docs/forge-reference.md`, `skills/claude-code/SKILL.md` FORGE preamble, and checked-in `.forge` examples aligned with compiler/runtime source truth as language work lands. **Layer 1** (`.github/workflows/forge-surface-hint.yml`) posts/updates a single checklist comment on any PR that touches `grammar/**`, `src/ast.rs`, `src/parser.rs`, `src/resolver.rs`, `src/checker/**`, `src/runtime/**`, `src/main.rs`, or `src/build.rs` — zero LLM cost, just an author-time nudge. **Layer 2** (`.github/workflows/forge-surface-audit.yml`, Mondays 07:00 UTC + manual dispatch) invokes `claude -p` non-interactively with `scripts/audit-forge-surface.prompt.md`, enforces a path-guard that rejects any edits outside `docs/`, `skills/`, `examples/`, `workflows/`, and `CHANGELOG.md`, runs `cargo fmt --check` / `clippy -D warnings` / `cargo test` / `scripts/check-forge-examples.sh`, and if the diff is non-empty opens a draft PR `chore: FORGE surface audit (YYYY-Www)` labeled `surface-audit`. Requires repo secret `ANTHROPIC_API_KEY`. Does not replace `tests/example_validation_tests.rs`; complements it (#229)
- `WakeService` + `CronDriver` + `mode: spawn` (T5 scheduler MVP): the runtime half of the schedule subsystem introduced by #331. New `src/runtime/wake_service.rs` owns a tokio task spawned by `SystemRuntime::start` after agents subscribe; it reads declared schedules from `AgentDecl.schedules`, persists per-(agent, schedule) rows in a new redb `FORGE_SCHEDULES` table, and — on each tick — publishes a bus event named after the schedule, carrying the `prompt:` text in `fields["prompt"]`. Agents consume scheduled events through the normal `on <schedule_name>` handler path — the agent event loop at `src/runtime/agent.rs:772` is unchanged (the issue's load-bearing contract). Four differentiators over OpenClaw's reference scheduler ship as specified: (I) compile-time correctness via #331; (II) wall-clock is a `Clock`-trait oracle on the determinism boundary, with `SystemClock` / `MockClock` / `RecordedClock` impls and a replay test proving identical firing sequences across writer and replay passes; (III) a caller-injected budget gate (v1: session-level `CostTracker`, per-agent upgrade path wired in the hook signature) emits `schedule_skipped_budget` and defers; (VIII) a transactional claim via `ForgeStorage::try_claim_schedule` (redb write-txn serialization) gives exactly-once semantics for concurrent in-process dispatchers; cross-process isolation is enforced one level up by redb itself (a second `Database::create` on the same `.forge-data/` file fails with "Database already open" — a stronger guarantee than a cooperative lock file). `CronDriver::next_fire` covers all three `WhenExpr` forms (`daily at`, `every`, raw 5-field cron) using the existing `croner = "3"` dependency — no new cron crate. Five new tracer events: `schedule_fired`, `schedule_skipped_concurrent`, `schedule_skipped_budget`, `schedule_errored`, `schedule_claim_lost`. `catchup_policy: once` is hardcoded for v1 (AST extension deferred); `precision: high` bumps the tick from 60s to 1s; declared-but-removed schedules are GC'd at registration time. Wires into real forge-sensei (`workflows/forge-sensei/server/agent.forge` now declares `schedule mastery_review: daily at "09:00" mode: spawn`, replacing the manual `/update_mastery` CLI trigger) and a self-contained smoke fixture (`examples/agents/mastery-cadence-smoke/`, registered in `examples/validation.toml`). 37 new tests (7 clock, 11 storage, 15 wake_service unit, 5 integration including the RecordedClock replay determinism test and a 16-way concurrent-claim race). Unblocks #333 (`mode: wake` dispatcher), #334 (CorrelationDriver), #335 (WebhookDriver), #336 (Observer schedule lane), and T5 mastery cadence for forge-sensei (#332)
- `schedule` block grammar + AST + parser + compile-time checker (foundation for the WakeService subsystem): new top-level block inside `agent_decl`, parallel to `timer_field` but durable and cross-session. Three `when:` forms (`daily at "HH:MM"`, `every <duration>`, `cron "m h dom mon dow"` — strict 5-field Unix via the new `croner` dependency) and two `mode:`s (`spawn` requires `prompt:`, `wake` requires `emit:` or a paired `on <name>.tick` handler). New `schedule_checker` pass emits ten span-annotated diagnostics (missing `when:`/`mode:`, spawn-without-prompt, wake-without-pair, duplicate name, duplicate option, invalid cron, invalid time literal, zero duration, name collision with timer or handler event, plus warnings for extraneous `emit:` under spawn or `prompt:` under wake). Runtime dispatch still unimplemented — a well-formed `schedule` block parses and checks green but does not yet fire. Blocks #332 (CronDriver MVP), #333 (wake-mode rehydration), #334 (CorrelationDriver / T4.4), #335 (WebhookDriver / T4.2), and #336 (Observer schedule lane). 27 new tests (11 parser golden ASTs + 16 checker variants). Grammar reference docs updated with a new "Schedules" section (#331)
- Mastermind agent pattern (T1.2): new `examples/agents/mastermind-pattern/` packages the classify-and-dispatch topology first proven by T1.1's `clone-dev-skeleton` into a named, documented, self-contained reference example. `main.forge` (~140 lines) carries the minimal shape — `TicketInbound` → mastermind classifies via `reason` with defensive `if kind ==` branching → `TaskRouted(task_id, target_agent, ...)` → two `say`-only specialists filter with `subscribe TaskRouted where target_agent == "<self>"` → one `org_warden manages [mastermind, support_specialist, billing_specialist]`. `README.md` documents the four invariants (classification / target_agent routing / persistent `task_id`+`task_graph` / single warden), a when-to-use-vs-not table naming `inbound-triager` (single-hop), `workflows/dev-cycle` (sequential pipeline), `slack-adapter` (fan-in adapter), and `approval-gate` (human-gated single flow) as alternative shapes, a recipe for adding a new specialist, correlation-id conventions, warden integration guidance, and a reference table of adopters. Zero new runtime primitives; self-contained (`[skills]` empty, Haiku + `quality_tier=balanced` pinned in `forge.config.toml` to prevent warden-budget escalation on first curl). Downstream issue #305 (T6.1 meeting ingest) flagged to adopt by reference (#295)
- Mastery-over-time Observer tile (T5.3): new `/__forge/inspect/mastery` endpoint returns per-(specialist, project) level transitions (parsed from `mastery-{specialist}-{project}` knowledge-store entries written by T5.2) and per-task `review_rounds` history from a new `TaskHistoryAggregator` that subscribes to `TaskCompleted` on the event bus. New Observer tile (`examples/observer/static/js/mastery.js` + Mastery tab) renders three panels: mastery score over time (D3 multi-line chart per specialist with novice/apprentice/journeyman/expert bands), approval-asks-per-task trend (D3 bars with regression line — the #292 proof-point visualization), and a summary table. Frontend refetches on SSE `TaskCompleted`/`MasteryUpdated` emissions (no SSE payload enrichment needed). First brick of T7 cockpit (#308); aggregator is reusable (#304)
- Task graph in mastermind memory (T4.1): `examples/agents/clone-dev-skeleton/main.forge` replaces the flat `task_graph: Text[]` of pipe-delimited strings with a typed `TaskNode[]` graph (`{task_id, status, blocked_on, specialist, project}`), adds four events (`TaskBlocked`, `TaskCompleted`, `UnblockTask`, `CycleDetected`), and extends the mastermind with `on TaskBlocked` (1-hop cycle refusal → emits `CycleDetected` and escalates via warden) and `on TaskCompleted` (scans dependents, emits `UnblockTask` for any that become fully free; completed node flips to `status: "done"`, remaining blockers drop the completed id from `blocked_on`). Graph persists via `memory persistent` (leverages #57). Two smoke endpoints (`POST /task_blocked`, `POST /task_completed`) drive the flows end-to-end pending T4.2 cross-project producers. Cycle detection is intentionally shallow (1-hop, per DoD's "simple cycle detection"); deeper wedges fall through to the warden's escalate-after-3 policy (#299)
- Swarm mastery FSM (T5.2): new `SwarmMastery` states (novice → apprentice → journeyman → expert with regression paths), `MasterySignal` + `MasteryUpdated` events, and per-(specialist, project) mastery tracking in `workflows/dev-cycle/main.forge`. On `TaskCompleted`, a `swarm_mastery_coordinator` agent attributes signals per specialist (planner/release_manager own merged, implementer/tester own `ci_passed_first_try`, reviewer owns `review_rounds`) and fans out `MasterySignal` events to `swarm_mastery_tuple` children — one spawned per (specialist, project) tuple. Each tuple accumulates clean/regress counts, computes mastery score via `compute_swarm_score`, transitions its `SwarmMastery` lifecycle, and persists level changes into the knowledge store under `mastery-{specialist}-{project}`. Runs side-by-side with (does not replace) the sensei conformance-based mastery FSM (#303)
- Outcome-driven learning loop (T5.1): `workflows/dev-cycle/main.forge` now emits `TaskCompleted(task_id, outcome, ci_passed_first_try, review_rounds, time_to_merge, reverted_within_7d)` from the release_manager on `PRMerged`, and each of the five specialists (planner, implementer, tester, reviewer, release_manager) subscribes to its own task's completion to emit `LessonExtracted(task_id, agent_id, category, content, confidence)` and `learn` a perspective-specific lesson ("this plan shape → outcome", "this error pattern → fix", "this coverage gap → miss", "this objection → response", "this PR shape → merge path") into the shared knowledge store under agent-scoped category prefixes (`lesson-{agent}-{repo_slug}`). `ci_passed_first_try` and `review_rounds` signals are threaded from tester/reviewer through `AcceptanceMet` and `PRMerged` (#302)
- Slack adapter agent (`examples/agents/slack-adapter/`): one agent wraps all outbound Slack. Specialists stop calling `skill.slack.*` directly and instead emit seven typed events — `PostApproval`, `PostApprovalResult`, `PostMessage`, `PostThreadReply`, `AddReaction`, `RequestHuman`, `WardenEscalation` — which the adapter handles through a shared template library (five plain-text templates for T3.1; rich Block Kit deferred). Pool of 1 worker with `strategy: fastest` provides serialized rate-limit backpressure. Migrates `pr-review-bot` and `approval-gate` to emit events instead of calling Slack skills directly; both drop `skill.slack` from their project manifests. A `smoke.forge` sibling exposes one HTTP endpoint per event for live verification. Live-verified against a real Slack workspace: all seven event types deliver end-to-end (incl. Approve/Reject buttons with correlation). Canonical "adapter" pattern for the clone-developer track (#298)
- Slack skill `send_approval` capability is now fully wired: previously declared without an executor (silent-success stub), it now posts `chat.postMessage` with interactive Block Kit buttons whose `value` fields encode `approved:{request_id}` / `rejected:{request_id}` for webhook correlation (#298)
- Implementer iteration loop: on test failure the implementer now diagnoses failures via a dedicated `diagnose_failures` task before generating fixes, tracks per-iteration diagnosis history in `memory.iteration_log`, and escalates with structured context (issue ID, iteration count, diagnosis history, last failure output) when the configurable `memory.max_iterations` cap is reached. Warden `dev_lead` serves as backstop. Both `dev-cycle/main.forge` and dogfooding `dev-cycle.forge` updated (#296)
- PR history miner agent (`examples/agents/pr-history-miner/`): mines merged PRs from a GitHub repo, characterizes each diff with `reason`, summarizes reviewer feedback, and stores structured decision-history entries in the knowledge store via `learn` with `category: "pr-decisions-{project}"`. Idempotent via persistent watermark, resumable across restarts, rate-limit aware. Seeds the knowledge store for T2.2 (reviewer consults prior decisions) (#294)
- GitHub skill: `list_prs(repo, state, limit)`, `get_pr_reviews(repo, pr_number)`, `get_pr_diff(repo, pr_number)` — three new deterministic executor capabilities for PR history mining and review analysis

### Fixed
- Clone-dev reviewer Gate 3 now resolves Slack routing before posting merge
  approvals: `slack.approval_channel` wins, then the inbound event channel,
  then `slack.default_channel`, and recovery, timeout, approval, merge, and
  rejection notifications reuse the same resolved channel instead of emitting
  `PostApproval(channel: "")` from GitHub issue wake paths (#430).
- Clone-dev reviewer Gate 3 now checkpoints repaired PR and CI state before
  expensive PR-history review, skips diff characterization on trusted green
  human-approval paths, and can recover an existing branch PR after restart to
  emit approval or escalate deterministically with recovered PR context (#426).
- Clone-dev implementer repair loops now allow the configured number of
  `max_iterations` repair attempts before escalating, so a third TypeScript
  failure can still receive the minimal import fix instead of stopping after
  diagnosis. Added coverage for duplicate `path` imports plus missing Vitest
  `beforeAll` imports in the playground proof-run shape (#424).
- Clone-dev reviewer closeout now carries real issue context into PR drafting,
  repairs existing PR bodies before any merge path, includes a deterministic
  `Closes <repo>#<issue>` reference, and explicitly closes the source issue
  after merge as a fallback so seeded issues cannot remain open after a
  successful PR merge (#421).
- Clone-dev GitHub issue wake ingestion now uses the same canonical
  wake-secret store for `forge wake` and `forge serve`, so signed
  `/wake/mastermind/github_issue_opened` requests registered by the CLI reach
  the declared webhook handler instead of returning `404 unknown webhook`.
  Added a composed clone-dev HTTP regression that proves a nested
  GitHub `issues.opened` payload reaches `IssueAssigned` with the
  TypeScript playground `test_cmd`; GitHub webhook `ping` handshakes are now
  accepted without publishing into the typed issue event (#412).
- Clone-dev TypeScript proof-run guidance and regressions now require
  `npm ci` before typecheck/test/build, and fix iterations with no staged
  source diff skip the source commit path while re-running tests (#415).
- Dev-cycle implementer now trims normalized generated shell, rejects empty
  shell bodies after Markdown fence removal, and has runtime regressions proving
  fenced `bash` responses are executed without passing fences to `sh -c` or
  tripping the escalation path (#414).
- System-arrow routing now preserves typed event boundaries: a routed event is
  delivered to the downstream agent only when that agent subscribes to the
  event name. Planner `PostMessage` status events therefore still reach
  `slack_adapter` but no longer enter `implementer` through its unrelated
  `ImplementationApproved` subscription (#413).
- Clone-dev GitHub issue wake path now accepts real nested GitHub
  `issues.opened` payloads, flattens label objects into the internal
  `GithubIssueOpened` routing event, and resolves `test_cmd` from
  `clone-dev.toml` defaults or per-repo config instead of hard-coding
  `cargo test`. Adds a fixture-backed TypeScript playground regression
  proving `IssueAssigned` receives `npm run typecheck && npm test &&
  npm run build` (#412).
- Clone-dev playground proof-run guidance now pins `ncmlabs/forge-playground` as
  a Rust target on default branch `main`, with a documented preflight for the
  Rust seed issues #13-#22. This closes the mismatch that made #372's first run
  clone the old Go branch and fail `cargo test` with no `Cargo.toml` (#404).
- Slack approval cards now JSON-escape Block Kit `mrkdwn` text before posting, so Gate-2 and reviewer approval cards survive multiline plans with Markdown, backticks, quotes, and code blocks instead of failing while plain Slack messages continue to work. Adds `{json:param}` deterministic skill-template expansion for safe JSON string insertion inside argv templates and pins `skills/slack.send_approval` with a regression test that parses the generated `blocks=` payload (#403)
- Slack approval cards now have #401-specific coverage for quotes, backslashes, and newlines through the deterministic `send_approval` command path, and `slack_adapter` logs Slack's returned error text when approval posting fails so future `invalid_blocks_format` regressions are visible instead of silent (#401)
- Skill failures now route through `when sure / else` instead of crashing the handler (#375). The `skill.*` call site in `src/runtime/executor.rs:2399` previously mapped every `SkillError` to `RuntimeError::FlowError`, which propagated as a handler-level error and bypassed the `when/else` dispatcher — so any transient CI hiccup (`skill.github.check_ci` returning non-zero, rate-limits, branches with no CI yet) crashed the dev-cycle reviewer mid-run, left it stuck short of `awaiting_approval`, and lost all accumulated per-issue memory on warden restart. The call site now demotes `SkillError` to a zero-confidence `ConfidentValue` carrying the error text via a new `ConfidentValue::from_skill_error` constructor (`src/runtime/confidence.rs`), aligning `skill.*` semantics with `reason`/`classify` — the weak-outcome ⇒ low-confidence ⇒ routed-through-else contract is now uniform across LLM and skill calls. The fix auto-heals every latent crash on other `skill.*` call sites across the dev-cycle workflow (`create_pr`, `merge_pr`, `send_message`, `delete_branch`). New regression test `skill_error_routes_through_else_instead_of_crashing_handler` in `tests/skill_integration_tests.rs` manually constructs a `LoadedSkill` whose capability shells out to `false` (guaranteed non-zero exit ⇒ `SkillError::ExecutionFailed`) and asserts that `TaskExecutor::run` returns `Ok`, the `else` branch ran, and the `sure` branch did not — the test fails on the pre-fix `FlowError` path and passes after. Dev-cycle reviewer's `[reviewer] CI check uncertain` log line now interpolates `{ci_result}` so the error text is visible downstream without a grammar change. Out of scope: per-call `on fail:` syntax for skill calls (grammar change) and workflow-side `memory.ci_status` plumbing (blocked by `when -> assignment` not being in `statement_inline`) — both unnecessary once the runtime contract is fixed (#375)
- Surface audit path-guard now ignores untracked files outside the commit scope. `scripts/audit-forge-surface.sh` previously fed all `git status --porcelain` output through the allow-list, so any untracked runtime artifact at the repo root (e.g. `.forge-data/`, a session cache, a tmp dir) tripped the guard with exit 3 even though the subsequent `git add docs skills examples workflows CHANGELOG.md` could never have committed it. The guard now filters `??` entries before checking offenders, and drift detection is independently scoped to the allow-list so a new file the audit legitimately creates inside `docs/`/`skills/`/`examples/`/`workflows/` is still detected. New `scripts/test-audit-path-guard.sh` (19 assertions) pins the invariant: untracked-outside-allow-list → ignored, tracked-outside-allow-list → flagged, untracked-inside-allow-list → drift, anchored regex never false-matches `src/docs/`. Closes the #345/PR #347 follow-up — the `.gitignore` workaround there stays as belt-and-braces (#348)
- Session `AgentResult.cost_usd` now reflects the adapter's reported total instead of always being 0 in `--print`/`stream-json` modes. `SessionManager::inject_cost` previously overwrote the `cost_usd` field (already populated by `parse_final` from `total_cost_usd`) with the session accumulator, which only grows via `SessionDriverEvent::Progress { cost_delta_usd }` — Claude CLI's streaming `assistant` events carry no per-turn cost, so the accumulator stayed at 0 and clobbered the final total. `inject_cost` now reconciles the two sources (max), updates `SessionState.cost_usd` in place, and emits `BudgetUpdated` so tracer/status queries see the authoritative total. `examples/session/session_claude_e2e.forge` now prints a non-zero `cost_usd` (#272)
- Agent-originated `emit` now reaches the SSE `/__forge/events` trace stream. `forge serve` previously built the shared `EventBus` with a `None` tracer, so `EventBus::publish` — the path exercised by the agent handler drain (`agent.rs:drain_event_sink`) — silently skipped `event_emit` / `event_delivered` tracing. Endpoint emits appeared only because the executor traced them a second time on the side. The fix injects `executor.tracer().cloned()` into `EventBus::new_shared` at both serve entry points (watch + non-watch) and removes the now-redundant explicit `event_emit` call on the endpoint path, leaving the bus as the single source of emit/delivery tracing. Observer tiles (#299, #300) that render agent fan-out in real time no longer need `HandlerCompleted`-based workarounds (#325)
- Knowledge store dual-instance bug: `ingest-fact` and `learn-from-session` data is now immediately queryable via `recall`/`query` without a pretrain cycle. The agent and endpoint executor now share a single `SharedKnowledgeStore` (`Arc<Mutex<KnowledgeStore>>`) instead of creating separate instances. In interpreter mode (`forge serve`), endpoints previously had no knowledge store at all (#309)
- Knowledge store O(N²) corpus build: `add_entry` now uses incremental `index_entry` (O(1) per add) instead of full `rebuild_index` (O(N) per add). Content deduplication prevents the same fact from being stored multiple times (#280 quick-fix)
- Hot-reload now preserves the knowledge store across code changes in `forge serve --watch`, matching the existing storage and session manager preservation pattern

### Changed
- FORGE surface audit (2026-W16): `docs/forge-reference.md` reserved-keyword list now matches `grammar/forge.pest` exactly (added 16 missing hard-reserved tokens: `downgrade`, `to`, `recall`, `learn`, `spawn`, `find`, `retire`, `exec`, `exportable`, `import`, `from`, `as`, `command`, `background`, `session`, `schedule`); warden failure-types table gains `contradiction` and "five failure types" corrected to "six" throughout; schedule status note updated to reflect `WakeService`/`CronDriver` shipping in #332/#333; `skills/claude-code/SKILL.md` preamble adds `schedule` (`mode: spawn`, `mode: wake`) as a fully-dispatched FORGE surface.
- Surface audit now understands contextually-reserved keywords. `grammar/forge.pest` gains a structured `// ---- Contextual keywords ----` annotation block above the `keyword` rule listing every token-to-enforcing-rule mapping (search → search_expr, can → can_signature, on → on_handler, etc.). `scripts/audit-forge-surface.prompt.md` teaches the auditor that `docs/forge-reference.md` distinguishes two classes: "Reserved keywords" (must match the `keyword` rule exactly) and "Additional contextual keywords" (a curated subset of the annotation — never auto-remove unless absent from both sources; never auto-add). Relocates `search` from the hard-reserved doc list to the contextual list where it belongs — this is the drift PR #341 tried to address via deletion. Future weekly audits now produce zero diff on this front (#345)

### Added
- Clone-dev walking skeleton (`examples/agents/clone-dev-skeleton/`): proves the 3-hop topology `HTTP → mastermind → specialist → Slack` end-to-end using only existing runtime primitives. The mastermind classifies inbound `/clone_dev` tasks via `reason`, assigns a `task_id`, and emits `TaskRouted(task_id, target_agent, kind, ...)`; `pr_reviewer` (forked from `pr-review-bot` with the body intact) and `echo_specialist` subscribe with `where target_agent == "<self>"` filters. `org_warden` supervises all three agents. First concrete move on the Clone-developer track (#292, Layer 3 kickoff) and the gate that unfreezes #184 dev-cycle-executor rescope (#293)
- Session + Knowledge integration (`examples/session/session_claude_knowledge_live.forge`): demonstrates the full learning loop — agent delegates a question to Claude Code via `session`, persists the answer with `learn from interaction`, and proves persistence with `recall`. Composes three primitives in one `forge run`-able program. Closes Phase 2 M11 (Knowledge School) (#273)
- Auto-dispatched `start` lifecycle handler: `AgentProcess::run()` now fires `on start` automatically when an agent comes up, so agents can self-initialize (memory setup, banners, kicking off work) without an external event-bus trigger. Closes a Composition gap that left `on start` handlers dormant under `forge run` (#273)
- `spawn` from `fn main` is now synchronous: when called outside an agent context, the runtime awaits the spawned agent's event loop instead of fire-and-forget. Lets `fn main` act as a supervisor that waits for child agents to retire (#273)
- Approval gate pattern (`examples/agents/approval-gate/`): standard ApprovalRequest/ApprovalResponse events, dedicated `POST /webhook/approval` endpoint handling Slack interactive payloads (form-encoded) and direct JSON, agent lifecycle with `waiting_approval` state, timer-based timeout with re-notification (up to 3 retries then escalate), filtered event subscription for request correlation. Updated Slack skill `send_approval` with `request_id` parameter for button-value correlation. Completes P2.M9 Orchestration (#182)
- Inbound Triager agent (`examples/agents/inbound-triager/`): subscribes to SlackMention, IssueCreated, and PRReviewNeeded events, classifies each via LLM into route/escalate decisions, emits TriageRouted events for downstream ProjectAgents, and escalates to humans via Slack. Includes persistent memory, knowledge store for learning routing patterns, warden supervision, and live Slack integration (#181)
- Session worker smoke test (`examples/session/session_claude_e2e.forge`): FORGE delegates to Claude Code to write a code-analyzer FORGE program, then validates it with `forge check`, executes it with `forge run`, and verifies the full cycle — proving language bootstrapping end-to-end (#241)
- Cross-platform install scripts: `install-sensei.sh` now works on macOS, Linux, and WSL. Replaced macOS-only `date -j -f` with portable `python3` fallback, added `--uninstall` flag for service teardown, and WSL/systemd preflight warnings. CI job verifies install/uninstall round-trip on Ubuntu (#257)
- Cross-platform `StartupManager` trait (`src/runtime/startup/`) with per-OS backends for launchctl (macOS), systemd user units (Linux/WSL), and schtasks (Windows). Generated FORGE server binaries now expose `install-service` / `service {start|stop|status|uninstall}` subcommands that emit JSON, replacing the macOS-only shell glue in `install-sensei-server.sh` (which is now a thin wrapper) (#254)
- Unified persistent storage root: new `[storage] root` key in `forge.config.toml` (with `FORGE_STORAGE_ROOT` env override and legacy `knowledge.store_path` fallback) routes CLI and server redb databases to the same file regardless of working directory. `ForgeStorage::open_from_config` / `resolve_root` replace the ad-hoc `./.forge-data` joins in main.rs and build.rs (#253)
- Agent lifecycle events on the tracer broadcast: `AgentStarted`, `HandlerStarted`, `HandlerCompleted` (status: `success` | `timeout` | `error` | `blocked_by_requires`, with `duration_ms` and `confidence`), and `AgentShutdown` (reason: `retire` | `channel_closed` | `error`). Automatically surfaces on `/__forge/events` SSE and the cost-aggregator channel so Observer and internal agents can see the runtime run itself (#255)
- `proc.exit(code)` runtime primitive: one-shot CLI handlers can signal a non-zero exit, translated by the generated dispatch into `std::process::exit(code)` without the error-formatting path (#258)
- forge-sensei client `check` command: reports `server ok` and exit 0 when `/api/status` is reachable, prints a clear unreachable message with start instructions and exits 1 otherwise (#258)
- forge-sensei client handlers now exit 1 when the server is unreachable (query/review/status/ingest/etc.), so shell scripts and CI can rely on the exit code (#258)
- forge-sensei native boundary split: shared/server/client FORGE projects now build separate server and pure HTTP client binaries, with client-safe API endpoints for sensei commands (#256)
- forge-sensei `/api/self-assess` endpoint: triggers built-in curriculum evaluation and persists mastery internally via `data.store` — no external assess.sh/cron needed (#247)
- forge-sensei status endpoints (`/api/status`, `/status` HTML) now reflect persisted mastery state instead of hardcoded 0 (#247)
- Half-open circuit breaker recovery: warden no longer terminates on trip — enters cooldown → probe → resume cycle, making servers self-healing when providers recover (#247)
- Generated server binaries now support `--check` (validate config + provider health), `--config <path>` (explicit config), and `--reset` (clear persisted state) CLI flags (#247)
- Startup health check and banner: servers print config source and provider reachability on boot, continue in degraded mode if providers are unreachable (#247)
- Server resilience integration tests: HTTP binding under provider failure, health check API, circuit breaker reset verification (#247)
- forge-sensei server/client deployment path: `forge build --entry/--source` can build the composed server binary, generated sensei CLIs can route commands through `--server`, JSON `/api/*` endpoints cover CLI workflows, and install scripts now install CLI/server wrappers plus a macOS LaunchAgent helper (#240)
- Toolkit agent knowledge transfer infrastructure: forge-sensei subscribes to `LearnedInsight` events from toolkit and specialist agents, closing the feedback loop so spawned agents' learnings compound in sensei's knowledge store (#167)
- `--version` flag for all FORGE agent binaries built with `forge build`, sourced from `forge.project.toml` version field (#167)
- Knowledge transfer integration tests: export-by-category with confidence cap, AgentTransfer source tagging, full seed→export→cap→merge→recall cycle (#167)
- Conformance tests for `subscribe` with compound `or` filter and spawn-with-knowledge runtime execution (#167)
- Example toolkit agent (`examples/agents/toolkit_demo.forge`) demonstrating spawn→recall→emit→absorb pattern (#167)

### Fixed
- Hardened the clone-dev dev-cycle proof path: the top-level clone-dev system
  now relies on explicit subscriptions instead of a `mm >> plan >> impl >> test
  >> review` arrow chain, implementer shell output is stripped of Markdown
  fences and executed through argv, implementer prompts require `mkdir -p`
  before heredoc writes, and the reviewer merges by branch selector instead of
  passing the verbose `create_pr` response to `github.merge_pr` (#372).
- forge-sensei `update-mastery` CLI command now actually advances mastery against a live daemon. Form-encoded POST bodies (e.g. `score=75`, sent by `web.post` with `Content-Type: text/plain`) previously flattened every value to `Text`, so `api_update_mastery(score: Number)` received `Text("75")`, failed the type check, and the client's `try web.post … or ""` collapsed the empty response into "server unreachable at http://127.0.0.1:3000". Extracted `coerce_to_param_type` in `src/runtime/http_server.rs` and wired endpoint parameter types through both the form-encoded POST branch and the GET query-string branch — now symmetric with the raw-body single-param path that already coerced. Also removed the `|| true` guard in `scripts/sensei-assess.sh` so a future regression surfaces instead of silently completing green (#282)
- forge-sensei `/api/ingest` (path-based document ingestion) now actually persists. The endpoint called `learn from document(path)` directly, but that primitive requires agent context — HTTP endpoints run outside any agent, so the runtime rejected it with "learn outside agent" and the CLI (`try web.post … or ""`) collapsed the error into "server unreachable". Rewrote the endpoint to emit `IngestRequested(source: "api")`, added a subscription + handler in `forge_sensei` that runs `learn from document(path)` inside agent context — the same pattern #284 established for `/api/ingest-fact`. Unblocks `scripts/pretrain-sensei.sh` phases 1–3, 5–6 (which had been silently failing every file against a live daemon) (#283)
- Agent stuck detector (`src/runtime/agent.rs::StuckDetector`) no longer trips on Unit-returning event-subscription handlers. `dispatch()` now skips `record_turn` when a handler completes without hitting a `give` — event-absorption handlers (`on LearnedInsight` and the like) do bounded side-effect work rather than produce a response, so feeding them into the Jaccard "all similar" check was both semantically wrong and, in practice, tripped stuck after 3 consecutive unit turns (empty `response_text` compares as Jaccard=1.0). Previously tanked `pretrain-sensei.sh` and the operational-readiness pipeline by tripping the warden circuit breaker after ~2 facts (#286)
- Subscribe filters can now reference agent memory. `AgentProcess::should_handle` binds `memory` into the filter eval env the same way `dispatch` does, so documented patterns like `subscribe LearnedInsight where category == memory.topic` (README, forge-reference, forge-sensei specialist) no longer error with `UndefinedVariable { name: "memory" }`, crash the agent task, and cascade into a warden restart loop. Latent bug uncovered while verifying the #286 regression test end-to-end (#286)
- forge-sensei `/api/ingest-fact` (and `POST /webhook/webhook_ingest`) now actually persist facts to the knowledge store. The subscription filter in `forge_sensei` was `where source == "toolkit" or source == "specialist"`, which silently rejected events emitted by HTTP endpoints (`source: "api"`) and webhooks (`source: "webhook"`) — the endpoint returned `Learned [CATEGORY]` while the event was dropped at the agent's event loop. Widened the filter to include `"api"` and `"webhook"` so external ingest actually reaches `learn` (#284)
- `tests/sensei_live_tests.rs` harness now builds and starts the declared `SystemRuntime`, matching production (`src/main.rs::serve_program`). Previously the harness created a server with an event bus but never spawned the `forge_sensei` agent, so every endpoint-`emit` → agent-`subscribe` path ran with no subscriber and regressions like #284 went undetected. Tests also route knowledge-store writes to a per-test tempdir instead of `~/.forge/sensei` (#284)
- forge-sensei client handlers (query/review/ingest/deep-dive/update-mastery) now form-encode their POST bodies (e.g. `question=...`) so the server can bind the parameters instead of failing with `undefined variable` (#258)
- `install-sensei.sh` default config now points to a vLLM server instead of stale Ollama localhost defaults; server wrapper uses `--config` flag for unambiguous config resolution (#247)
- Multi-file project builds (`forge build`) no longer fail on cross-file lifecycle references; checker now validates the merged program (#167)
- Quiz tutor example now runs cleanly with `FORGE_MOCK=1 forge run examples/agents/quiz_tutor.forge`, and mock-runnable examples reject checker warnings in the validation gate (#231)
- FORGE reference, training workflow doc, and local examples now cover implemented command/session/AgentResult/verification/knowledge/skill surfaces (#229)
- Anthropic provider now sends tool definitions and parses `tool_use` response blocks, enabling skill executor agentic loop (#198)
- OpenAI-compatible provider now sends tool definitions and parses `tool_calls` response fields (#198)

### Changed
- Skill capabilities can now opt into deterministic command execution metadata, letting simple `skill.*` operations bypass the LLM-mediated SKILL.md loop while keeping agentic fallback behavior (#237)
- Bumped `redb` from v2 to v4 and MSRV from 1.85 to 1.89 (#235)

### Added
- Mock-only FORGE example validation gate: every checked-in `.forge` example is classified in `examples/validation.toml`, expected-error examples assert diagnostics, live/external examples are counted as skipped, and `scripts/check-forge-examples.sh` runs the fast `FORGE_MOCK=1` validation path (#231)
- Slack skill — bidirectional Web API via `curl` with 13 typed capabilities: send-message, send-rich-message (Block Kit), reply-thread, add-reaction, list-channels, read-history (incremental polling), read-thread, detect-mentions, send-approval (interactive buttons + webhook callback), edit-message, delete-message, pin-message, member-info (#177)
- GitHub skill — `gh` CLI wrapper with 8 typed capabilities: create-issue, list-issues, create-branch, create-pr, check-ci, merge-pr, delete-branch, close-issue (#176)
- Contradiction events and warden integration: `Contradiction` failure type in grammar/AST/parser/checker, `AgentSignal::Contradiction` variant, `SessionEvent::ContradictionDetected` with `session.contradiction` EventBus payload, `ContradictionSummary` persisted in session state for resume, verification gate in executor blocking high-risk actions on contradicted results (#205)
- Default contradiction escalation policy: nudge → restart (after 2) → escalate (after 4) — built-in fallback when no explicit `on contradiction:` warden policy exists (#205)
- Warden signal channel in SessionManager: contradictions detected during session verification are automatically reported to the warden for policy resolution (#205)
- Verification engine: 5-stage validator pipeline (schema, reference, environment, execution, policy) that resolves pending `VerificationResult` from claims to `Verified`/`Insufficient`/`Contradicted`/`Error` by checking real filesystem and test state (#204)
- `VerificationEngine` orchestrator with pluggable `Validator` trait, integrated into `SessionManager.mark_completed()` for automatic verification on session completion (#204)
- Risk classification helper `classify_risk()` — derives `RiskClass` from AgentResult fields and metadata side-effect markers (#204)
- Verification contract types: `Claim`, `Evidence`, `VerificationResult`, `Contradiction`, `RiskClass` — runtime claim-evidence-verification model for trust progression, accessible via `AgentResult.metadata.verification` (#203)
- Implicit claim extraction from AgentResult fields: `files_changed`, `tests_run`/`tests_passed`, and `plan` automatically seed verification claims during session result parsing (#203)
- `VerificationResult` predicates: `is_verified()`, `is_contradicted()`, `is_actionable(max_risk)` for downstream approval gates (#203)
- Sandbox isolation: `isolate worktree "branch"` modifier on `spawn` and `session` creates a git worktree at `.forge-data/worktrees/{branch-slug}/` for filesystem isolation, with automatic cleanup on agent retire or session completion (#194)
- Session polling + event integration: `SessionManager` publishes typed events (`session.progress`, `session.complete`, `session.failed`, `session.cancelled`) directly to `EventBus`, enriched with timestamp, message, duration, and final status fields (#192)
- Timer-based session polling with configurable interval (default 5s) — publishes `session.poll` events for active sessions to EventBus (#192)
- `session.status(id)` imperative expression — query session state from FORGE code, returns Record with `status`, `cost_usd`, `started_at`, `updated_at`, `error` fields (#192)
- Declarative adapter system: `ADAPTER.toml` format for CLI agent integration with field mapping, permission modes, and progress detection (#191)
- Built-in adapters for Claude Code (`adapters/claude/`) and Codex (`adapters/codex/`) with verified CLI patterns (#191)
- `ConfigDrivenDriver` — generic `SessionDriver` that reads any ADAPTER.toml and handles process spawn, stdin piping, stdout parsing, and AgentResult extraction (#191)
- Adapter resolution chain: project local → installed → built-in, with `[adapters]` section in `forge.project.toml` (#191)
- Generic fallback adapter for arbitrary CLI agents (command = agent name, text output, 0.5 confidence) (#191)
- `SessionManager` runtime for long-running external agent sessions with UUID-backed session IDs, persisted JSON state under `.forge-data/sessions/`, startup `resume_all()`, progress listeners, budget enforcement, and graceful cancel escalation (#190)
- `session` runtime execution in `TaskExecutor` with `on progress` / `on complete` hook emission, `Text`/`AgentResult` output coercion, and lifecycle tracing for Principle VIII (#190)
- `session` expression front-end: grammar, AST, parser, checker, resolver, cost estimation, and runtime placeholder support with `agent`, `prompt`, `tools`, `timeout`, `budget`, `gives AgentResult`, and `on progress`/`on complete` emit hooks (#189)
- `AgentResult` built-in type — standard typed result contract for agent/session runs with 9 fields: `plan`, `patch_summary`, `files_changed`, `tests_run`, `tests_passed`, `cost_usd`, `confidence`, `approval_needed`, `metadata` (#193)
- `AgentResult` constructor with default fields: `AgentResult()` or `AgentResult(plan: "fix bug", confidence: 0.9)` — unspecified fields get zero/empty defaults (#193)
- `AgentResult` confidence sync: the `confidence` field value propagates to the `ConfidentValue` wrapper, enabling `when result.sure ->` branching (#193)
- Agent-to-CLI delegation research doc for Claude Code and Codex, including session adapter and AgentResult mapping tables plus live-tested invocation patterns (#165)
- Reference typed SKILL.md wrappers for Claude Code and Codex under `skills/` (#165)
- Rich SKILL.md capability signatures with multi-capability registration and compile-time validation of `skill.namespace.method(...)` calls (#164)
- `forge.project.toml` gains `[skills]` section for project-level skill declarations with `path` and `source` options (#163)
- Skill resolution chain: project local (`./skills/`) → installed (`.agents/skills/`) → global (`~/.forge/skills/`) with clear error on missing (#163)
- `skills-lock.json` integrity verification — warns when installed skill content diverges from lock hash (#163)
- Compile-time validation of `use skill.X` against project-declared skills via `CheckContext::with_skills()` (#163)
- Pure checker rejects `skill.*` calls inside `pure` functions (Principle II — determinism boundary) (#163)
- `command` expression primitive with optional `in`, `timeout`, and `background` modifiers (#160)
- Structured argv form for `command`: `command ["git", "commit", "-m", msg]` — safe, no injection (#160)
- `env` modifier for `command`: `command "build" env { RUST_LOG: "debug" }` (#160)
- `command` runtime execution — synchronous process spawning with structured record return (`stdout`, `stderr`, `exit_code`, `success`) (#161)
- `command` background mode — UUID handle-based lifecycle with `command.status()`, `command.output()`, `command.cancel()` (#162)
- `CommandManager` process manager with incremental output buffering, timeout auto-cancel, and graceful shutdown (#162)

## [0.1.0] - 2026-04-09

First release of FORGE — the agent-native programming language where LLM calls are oracle queries, not function calls. All 14 language primitives, 7 semantic checkers, full async runtime, and 3 showcase applications. 883 tests passing across unit, conformance, integration, and E2E.

### Added
- CLI introspection (#476): `forge schema <command>` prints the JSON Schema
  (2020-12) of that command's `--json` envelope — the shared envelope with
  `properties.data` replaced by the command's payload — `forge schema` alone
  prints the envelope with `data` left generic, and `forge schema --all`
  prints `{command: schema}`. The schemas are hand-written under `schemas/`
  (`data` is built ad hoc as `serde_json::Value`, so there are no Rust types
  to derive from) and embedded through the table in `src/cli_schema.rs`;
  `forge help --json` prints the command index clap cannot drift from —
  `{commands: [{name, about, args: [{name, long, required, takes_value,
  help}], json_supported}], exit_codes, env}`, nested actions included
  (`wake register`), with `json_supported` derived from the schema table.
  `tests/cli_schema_tests.rs` is the drift guard: it runs every command for
  real and validates stdout against `forge schema <command>`, so a payload
  that gains or renames a key fails until the schema is updated. `jsonschema`
  is a dev-dependency only. Plain `forge help` / `forge --help` are unchanged.
  Documented in `docs/forge-reference.md` §27.
- `forge run --dry-run <file>` (#477): parse, check, and print the static
  execution plan — the cost table of every LLM operation, then an `Effects:`
  list with one `kind  location` line per side-effect site (`command`, `exec`,
  `http`, `file.write`, `session`, `spawn`) in walk order — then the line
  `nothing was executed`. No provider is built, no executor starts, no process
  runs, and no agent is spawned. `--json` reports the #475 envelope with
  `command: "run"` and `data = {dry_run, file, operations, effects,
  total_tokens_in, total_tokens_out, estimated_cost_usd}`; exit codes follow
  `forge check` (`0` clean plan, `1` errors blocked the plan, `2` warnings
  only). `forge cost` reports the same estimate with `command: "cost"`, runs no
  checker and never blocks (human output unchanged, JSON `data` gains
  `effects`). `--dry-run` conflicts with
  `--record` and refuses `--manifest` for now. Effect sites come from the
  existing `src/cost_estimator.rs` walker; token totals are unchanged.

#### Core Language
- Core language with 14 primitives: task, flow, agent, pool, system, warden, event, states, pure, endpoint, type, contract, use, uncertain
- PEG parser (609 rules) with comprehensive error diagnostics and span tracking
- Semantic checkers: purity, boundary, states, requires, uncertain, spawn, warden supervision
- `when` confidence branching (`when result.sure -> ... else ->`) for handling LLM uncertainty
- `try ... or` fallback expressions for graceful error handling
- Pattern matching via `match` expressions
- `for` loops over iterables
- Template strings with `{var}` interpolation and `{!expr}` raw interpolation for Html context
- `.split(delimiter)` string method, `.join(delimiter)` array method, `.length` field access on Text
- Variable reassignment in nested scopes (`for`/`if`/`match` blocks)
- Array concatenation via `+` operator
- Mixed `Text + Html` and `Html + Text` concatenation
- `downgrade` warden response — new severity level between Nudge and Restart
- Safe record field access — missing fields return `Unit` instead of crashing

#### Runtime & Execution
- Async executor (tokio-based) with automatic DAG parallelism in flows
- Agent lifecycle with event loops, memory (persistent + ephemeral), timers, and subscriptions
- Event bus with typed pub/sub for inter-agent communication
- Pool management with round-robin and fastest-wins strategies
- Warden supervision with escalation ladders (nudge → downgrade → restart → replace → escalate)
- State machine validation and lifecycle enforcement
- System runtime orchestration — shared event bus, instance registry, warden snapshots
- `forge serve` boots system runtime (agents + wardens) alongside HTTP server when a `system` declaration is present

#### LLM Integration
- LLM provider support: Anthropic, OpenAI-compatible, Ollama, Groq, Mock
- Token cost tracking and estimation per call and per agent
- Confidence tracking with sources: Deterministic, LLMDirect, ConsensusAgreement, Derived, KnowledgeRecall, ExecResult, SkillInvocation
- Multi-turn tool-use in mock provider for deterministic testing
- Unified tool-use in `CompletionRequest`/`CompletionResponse`

#### Agent Ecosystem
- `memory persistent` keyword — typed memory fields survive process restarts via write-through to ACID storage (redb)
- Progressive learning: `knowledge`, `recall`, and `learn` primitives for persistent, searchable knowledge stores
- Knowledge categories with `category:` suffix on `learn` statements
- Agent instance registry for runtime discovery — `spawn`, `find`, `retire` lifecycle primitives
- Dynamic warden `adopt()`/`release()` for runtime supervision management
- Agent portability: `exportable` modifier, `.forgepkg.json` package format, `forge export`/`import`/`inspect` CLI

#### Web Runtime
- `Html` builtin type with automatic `text/html` Content-Type and auto-escaping for XSS prevention
- `html.layout(title, body)` and `html.escape(text)` built-in capabilities
- `markdown.render(content)` — Markdown to HTML with tables, footnotes, task lists, FORGE syntax highlighting
- HTTP client: `web.fetch(url)` and `web.post(url, body)` with catchable failures
- Web search: `search "query"` with configurable provider (SearXNG)
- Static file serving with `[server.static]` config and `asset()` URL helper
- Hot-reload development mode via `forge serve --watch`
- Webhook support with JSON parsing and optional HMAC-SHA256 signature verification
- `emit` in endpoint handlers for publishing events from webhooks
- Multi-file `forge serve` with `-s` flag for dependencies
- Boundary enforcement: `web.fetch()`, `web.post()`, and `search` restricted to `boundary: server`
- Root URL redirect (`GET /` → `/home`)
- Automatic storage provisioning (`.forge-data/server.redb`)

#### Data & Embeddings
- `data.store(key, value)`, `data.get(key)`, `data.list(prefix)`, `data.delete(key)` — persistent KV storage backed by redb
- Vector embeddings and semantic search — `data.embed(content)` generates vectors via OpenAI-compatible providers; `data.search(query, top_k)` performs cosine similarity search with confidence from similarity scores; `EmbeddingProvider` trait with OpenAI-compatible and Mock implementations; `VectorIndex` with JSON persistence; `[embeddings]` config section; costs tracked in Observer (#50)

#### Skill System
- `exec` primitive — first-class CLI execution returning `uncertain<Text>` with confidence from exit code; enforced by pure checker, uncertain checker, and tracer (#40)
- Host skill bridge — LLM-mediated SKILL.md execution via `skill.namespace.method()` syntax; agentic loop with tool-use; results capped at 0.99 confidence (#40)
- `SkillExecutor` wiring at all `TaskExecutor::new()` call sites; respects `[skills]` config

#### Build System
- `forge build` — package FORGE programs as standalone CLI binaries with embedded sources and runtime
- Multi-file composition via `forge.project.toml` manifest with cross-file symbol dedup
- `forge run --manifest` for multi-file execution without building
- Generated agent binaries with clap subcommands per handler, interactive REPL, and `--help`
- Config embedding: `--embed-config` bakes config into binaries with runtime override support
- `--dry-run` mode for build validation

#### Observer & Introspection
- Live trace stream — `/__forge/events` SSE endpoint streaming all trace events as JSON; `say` statements emit trace events; broadcast channel survives hot-reloads (#138)
- Runtime introspection API — `/__forge/inspect/*` endpoints for agent state, system topology, warden health, storage keys as JSON (#139)
- Agent topology visualization — live D3 force-directed graph (#141)
- Cost and confidence dashboard — live token counts, USD cost, per-agent breakdown, confidence histogram (#142)
- Failure injection API — `POST /__forge/inject/:type` for testing warden policies (stuck, crash, timeout, hallucination, budget) (#143)
- Standalone Observer app — SPA connecting to any FORGE server with tabbed dashboard, D3 topology, cost panel, swim-lane trace timeline (#144)

#### Showcase Applications
- **FORGE Wiki** — dogfooding web app demonstrating all 14 primitives; content agent (CRUD + lifecycle), search agent (confidence gating), doc generation flow (5-stage DAG), fact-checking pool (3-worker majority vote), warden supervision (5 failure policies), Tailwind + DaisyUI UI (#59-#66)
- **Sentinel** — AI-powered repo health dashboard; `exec` for git data, `exec >> reason` composition, skill-based deep analysis, parallel scan flow, 5 HTTP endpoints (#132)
- **Observer** — standalone SPA for live agent tracing, topology, cost tracking (#144)
- **forge-sensei** — self-referential learning agent written in FORGE; knowledge store, mastery progression (novice→expert), specialist apprentices, conformance-based assessment, Claude Code integration

#### Testing & CI
- 883 tests: unit (200+), conformance (85), grammar (104), parser (78), AST (53), checkers (104+), runtime (70+), integration (50+), wiki acceptance (52)
- End-to-end wiki acceptance tests covering all 7 subsystems
- Playwright E2E tests for wiki, observer, and embeddings
- Conformance test suite for language correctness validation
- CI/CD on ubuntu, macos, windows with MSRV 1.89
- FORGE syntax highlighting (Prism.js language definition)

#### Documentation & Tooling
- Wiki documentation: README (quick start, config, endpoints, deployment) and ARCHITECTURE (system diagrams, feature map) (#66)
- `CLAUDE.md` with project development rules
- Development lifecycle workflow spec (`workflows/dev-cycle.forge`)
- `forge-workflow` Claude Code skill for guided development sessions
- forge-sensei scripts: build, pretrain, consult, assess, smoke-test, cache management

### Changed
- forge-sensei rewritten as flagship FORGE application with 8 new constructs and objective assessment
- forge-sensei runs as standalone binary (`bin/forge-sensei`) with multi-hop recall for improved retrieval accuracy

### Fixed
- Wiki Auto Reference & Fact-Check Report UX — fixed Record serialization, improved extraction prompts (#124)
- Wiki Q&A and search grounded in actual doc content, eliminating hallucinated syntax (#122)
- Sentinel dashboard overflow — long text contained with scroll (#140)
- Sentinel analyst missing insight storage (#140)
