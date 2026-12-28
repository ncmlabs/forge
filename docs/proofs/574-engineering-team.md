# Engineering-team proof (#574)

This report records what FORGE can and cannot do today for a small engineering
team, using the checked-in fixtures under `tests/fixtures/engineering_team/`.
It is a mock-provider proof, not a benchmark of engineering quality.

## 1. How to reproduce

Prerequisites: a checkout of this repository, a Rust toolchain capable of
building the CLI, `bash`, `python3` 3.11 or newer (for `tomllib` in the budget
probe and the millisecond clock), coreutils `timeout`, and `date`. Either GNU
or BSD `date` works: timestamps come from Python, not from the GNU-only
`date +%s%3N` extension. Build once with `cargo build`, then run from the
repository root:

```bash
bash scripts/proof-engineering-team.sh
```

The script needs no network and no provider credentials. It pins the mock-only
`tests/fixtures/engineering_team/mock.config.toml` with `FORGE_CONFIG` for every
`forge` invocation that does not name its own config (the priced budget step
pins `gaps/budget.config.toml`), unsets `FORGE_APP_CONFIG` (as well as ambient
`FORGE_MOCK`, `FORGE_BUDGET`, `FORGE_PROVIDER`, `FORGE_TRACE`, `FORGE_OUTPUT` and
`FORGE_STORAGE_ROOT`), and points `HOME` at an empty temporary directory.
`src/config.rs` resolves `FORGE_CONFIG`, then `FORGE_APP_CONFIG`, then
`forge.config.toml` in the working directory, then `~/.forge/config.toml`; only
with no config anywhere does it fall back to mock on explicit `FORGE_MOCK=1` or
`FORGE_PROVIDER=mock`, and `FORGE_MOCK=1` also overrides `llm.default`. Because
the pinned `FORGE_CONFIG` exists and loads first, ambient app, checkout and home
configs cannot apply; unsetting `FORGE_APP_CONFIG`, using an empty `HOME` and
running every `forge` invocation in a fresh temporary working directory with
absolute fixture and binary paths are defense in depth. Each of the five
`*.steps.txt` scripts takes `ET_DIR` and `FORGE` from the environment (defaults:
the checked-in fixture directory and `target/debug/forge`), pins the same mock
config, and runs its `forge` invocations from fresh temporary working
directories too. `FORGE_MOCK=1` is no longer set by the proof; replay
(`forge test`) runs on the pinned mock config.

It runs every check twice, each pass in fresh temporary directories that are
removed on exit, compares the two passes' observations, and checks that each
pass ran the fixed list of required check names before printing `PROOF OK`. It
prints one `ok <name>` or `FAIL <name>` line per check and exits non-zero with
the failed check or missing check names named on any mismatch. `ET_DIR=<dir>`
points it at a copy of the fixture directory; the default is the checked-in
path. All five step scripts, including the now fast
`recovery/retry-cap.steps.txt` check, run in both passes.

`bash scripts/proof-engineering-team.sh --self-test` runs the proof twice with
stub `date` commands first on `PATH`: one printing `1003N`, and one mimicking
BSD `date` (`date +%s%3N` prints `<seconds>3N` and other formats pass through).
Each run must end with the complete `PROOF OK (99 checks, 2 passes)` line or
exit non-zero with a `proof:` message; a partial `PROOF OK` fails the self-test.

Expected last line:

```text
PROOF OK (99 checks, 2 passes)
```

Observed run time: about 16 seconds on this checkout (dominated by the two
one-second lease timers of the task-board fixture, one per pass).

## 2. What was built

The worked example in `tests/fixtures/engineering_team/team.forge` is:

1. A coordinator opens objective `O1` for packages `A` and `B`; a researcher
   recalls the seeded package-A finding, an implementer proposes `A1`, a
   reviewer runs the real check command on `artifacts/A1.txt`, and an auditor
   rebuilds the record from events.
2. `A1` is a draft, so the check fails while the reviewer's reason result is
   `.sure`; the coordinator rejects it as `failed_check` and the objective
   stays unverified. The implementer crashes on that rejection, the warden
   restarts it once, and the coordinator dispatches attempt 2 from memory.
3. `A2` passes the check. When `A2` becomes package A's current revision, the
   reviewer re-delivers its verdict on `A1` twice; both are rejected as `stale`
   by an explicit per-package revision comparison, which runs before the check
   result or reviewer confidence is looked at. `A1`'s check failed, so these
   late verdicts are not approvals. `B1` passes, and the objective becomes
   verified only after both packages are verified.
4. Closeout is requested twice; the second request is rejected as `duplicate`
   by an explicit completion count plus lifecycle comparison, because a failed
   `requires` cannot publish an event. The auditor then prints the record,
   compares it with the coordinator's snapshot, and all agents retire.
5. With the seed in the same working directory the record says
   `recalled=A:yes,B:no`; in a fresh directory without the seed it says
   `recalled=A:no,B:no`.

The final seeded record (`tests/fixtures/engineering_team/team.expected.txt`):

```text
objective=O1
attempts=A:2,B:1
verified=A:A2,B:B1
rejected=stale:2,failed_check:1,duplicate:1
completions=1
recalled=A:yes,B:no
audit_matches_coordinator=true
```

The auditor emits that record with one multi-line `say`, so its JSON
`data.output` is a one-element array containing the newline-separated record;
the script joins `data.output` lines with newlines before comparing with the
golden file.

## 3. Capability matrix

The ordered-inbox, shutdown and `--json` output rows rely on the fixes for
#550, #575 and #576, which this proof branch carries.

| Capability | Status | Evidence file | Command | Observed | Issue |
| --- | --- | --- | --- | --- | --- |
| Direct use of an unchecked command result is rejected | language-enforced | `tests/fixtures/engineering_team/errors/unchecked-command.forge` | `forge check tests/fixtures/engineering_team/errors/unchecked-command.forge` | Exit 1 with `E150`: command result `check` used before checking `check.success` | #484 |
| A failed deterministic check keeps the outcome unverified even when the reviewer is sure | language-enforced that the result is checked; the honest branch is application logic (see `gaps/gate-branch.forge`) | `tests/fixtures/engineering_team/verification.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge run tests/fixtures/engineering_team/verification.forge --json` | `check failed + reviewer sure -> unverified`; `check passed + reviewer sure -> verified` | #484 |
| A transition needs a lifecycle guard, and a statically checkable (exact) guard must name a declared edge | language-enforced; an opaque guard is accepted with warning `W040` and its edge is validated at run time only | `tests/fixtures/engineering_team/errors/unguarded-transition.forge` and `tests/fixtures/engineering_team/errors/illegal-transition.forge` | `forge check` on both files | Exit 1: `E044` unguarded transition and `E045` illegal `reviewing -> completed` | — |
| Ordered inbox, retire/shutdown and system output in `--json` | language-enforced | `tests/fixtures/engineering_team/team.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml FORGE_TRACE=1 forge run tests/fixtures/engineering_team/team.forge --json` from a temp cwd containing `artifacts/` and a seeded `ks` store | Exit 0; record in `data.output`; all agents retire and the system exits; trace has one warden Restart, zero `subscriber disconnected`, zero `channel full` | #575, #576, #550 |
| Restart on first crash, then escalation on the ladder, observed through warden events | language-enforced | `tests/fixtures/engineering_team/recovery/ladder.forge`, `src/runtime/warded.rs`, `src/ast.rs`, `tests/warden_events_tests.rs` | `bash tests/fixtures/engineering_team/recovery/ladder.steps.txt` | Exit 0; coordinator dispatches once from `Boot`, re-dispatches once from `WardenRestarted` (the replacement's repeated `Boot` does not dispatch), retires on `WardenEscalated`, and prints agent name and cause with no instance ids; `crash_restart=1`, `crash_escalate=1`, `subscriber_disconnected=0`. Limit: a `terminal: true` event is best effort, and the run's typed error and exit code remain authoritative (#603) | #603 |
| Recall is filtered by `project_id` | language-enforced | `tests/fixtures/engineering_team/knowledge/other-scope.forge` and `tests/fixtures/engineering_team/knowledge/recall.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge run tests/fixtures/engineering_team/knowledge/recall.forge --json` after seeding | Package A recall: `marker=yes`, `other=no`; package B recall: `own=yes`, `marker=no` | — |
| A late verdict on a superseded revision is rejected whatever it says | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `rejected=stale:2`; the reviewer's verdict on `A1`, re-delivered twice after `A2` became package A's current revision, is rejected by the per-package revision comparison before `check_passed` or `reviewer_sure` is looked at. `A1`'s check failed, so these are repeat failed-check verdicts; on its own this case does not show that a late positive approval of a superseded revision is rejected, and a passing approval of a superseded revision is not exercised | — |
| Both packages must be verified before the objective is verified | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `verified=A:A2,B:B1`; objective advances only once both packages are recorded verified | — |
| Duplicate closeout is rejected | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `completions=1`, `duplicate:1`; explicit completion count plus lifecycle comparison, because a failed `requires` cannot publish an event | — |
| Cross-publisher ordering and audit bookkeeping | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `ProposedAck` and `ObjectiveVerified` acknowledgements order the exchange; `audit_matches_coordinator=true`; `attempts=A:2,B:1` | — |
| Claimable task board with first-claim-wins and lease expiry | application logic | `tests/fixtures/engineering_team/gaps/task-board.forge` | `bash tests/fixtures/engineering_team/gaps/task-board.steps.txt` | First `forge run` process: exit 0; `T1` granted to `w1`, rejected for `w2`, then done; `T2` granted to `w2` and its lease expires. Second process with the same storage root restores and reports `ownership=T1:w1:done` and `ownership=T2:w2:expired` without granting again; the lease timer itself is in-process only. The example checks claims when granting, but its `Done` handler accepts a completion from a worker whose claim was rejected, so it does not establish safe reassignment; a stronger test would race two claims, expire and reassign the grant, reject the old holder's late completion, and let only the current grant finish once. | — |
| Command gate follows a result through aliases, task parameters, templates and loop iterations | language-enforced | `tests/fixtures/engineering_team/gaps/gate-alias.forge`, `tests/fixtures/engineering_team/gaps/gate-parameter.forge` and `tests/fixtures/engineering_team/gaps/gate-template.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge check tests/fixtures/engineering_team/gaps/gate-alias.forge` (same on `gate-parameter.forge` and `gate-template.forge`) and `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge run <file> --json` for each file | `forge check` exits 1 with `E150` (`used before checking 'check.success'`) for all three; `forge run --json` exits 1 with `data.blocked=true`, `data.output=[]` and an `E150` diagnostic. Strict rules: a result is checked on the name bound to it, in the iteration that produces it; `requires` gives no gate credit. `gaps/gate-branch.forge` still checks OK and runs to `verified`: it inspects `check.success` but returns `verified` on both branches, so the gate proves inspection, not honesty (application logic). | #577 |
| Terminal lifecycle state survives restore | language-enforced | `tests/fixtures/engineering_team/recovery/resume.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge check tests/fixtures/engineering_team/recovery/resume.forge` and `bash tests/fixtures/engineering_team/recovery/resume.steps.txt` | Check still exits 2 with only `W041` (destination-only terminal state warning); transcript after `CLOSED` reports `REPORT\|objective=O1\|verified=A2\|completions=1\|lifecycle_before=closed`, rejects `open "O2"` with `ALREADY_OPEN\|lifecycle_before=closed` and `closeout` with `NOT_OPEN\|lifecycle_before=closed` | #578 |
| `max_retries ... then escalate` is terminal | language-enforced | `tests/fixtures/engineering_team/recovery/retry-cap.forge` | `bash tests/fixtures/engineering_team/recovery/retry-cap.steps.txt` | Exit 1 in under 5 s (the `timeout 10` wrapper does not fire); trace has one `Restart`, one terminal `Escalate`, zero probe cycles; the error envelope names the limit: `warden 'foreman': agent 'worker' failed 2 times within 10s; escalated`. Limit: stopping agents is best-effort (#613). | #579 |
| Configured budget stops the run | language-enforced | `tests/fixtures/engineering_team/gaps/budget.forge` and `tests/fixtures/engineering_team/gaps/budget.config.toml` | `bash tests/fixtures/engineering_team/gaps/budget.steps.txt` | Priced config: exit 1, runtime-error envelope `budget exceeded: spent $0.0140 of $0.0010`, `data.output=[]`, `llm_calls=1`, `warden_events=1`, exactly one `budget_exceeded` trace event and one Budget `Escalate` ward action. Plain mock config: exit 0, all six calls, output matches `budget.expected.txt`. Limit: post-call stop on calls FORGE makes itself; sessions and health checks are excluded (#617). A budget error from a detached descendant under `fn main` or from an agent re-created by a wake now stops the run (#623, #624); not covered: an agent woken under `forge serve` after its system finished, and agents spawned by pool workers. A `FORGE_CONFIG` path that does not exist is ignored (#625). | #602 |
| Recall has a caller-chosen bound | gap | `tests/fixtures/engineering_team/knowledge/limit-error.forge.txt` | Copy to a temporary `.forge` file and `forge check` | Exit 1 with `E001` parse error at `recall "{q}" limit 2` | #604 |
| Corrected knowledge supersedes the old entry and scope is access control | gap | `tests/fixtures/engineering_team/knowledge/same-scope.forge` | `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge run tests/fixtures/engineering_team/knowledge/same-scope.forge --json` | `supersede=none` (both the original and corrected text are returned); `scope=filter` (`project_id` is self-declared, not access control) | #604 |
| Run usage matches the trace summary and replay spends nothing | CLI summary and accounting | `tests/fixtures/engineering_team/team.forge` | Team command above and `FORGE_CONFIG=tests/fixtures/engineering_team/mock.config.toml forge test tests/fixtures/engineering_team/team.forge --json` | Fresh run: 5 `llm_response` trace events sum to `tokens_in=25`, `tokens_out=15`, matching `data.summary` `llm_calls=5`, `tokens_in=25`, `tokens_out=15`; replay: `data.summary` reports `llm_calls=5`, `tokens_in=0`, `tokens_out=0`, `cost_usd=0` | — |
| Cost, confidence and warden actions are attributable per role and attempt | closed for attribution (#605); warden events published (#603) | `tests/fixtures/engineering_team/team.forge`, `tests/fixtures/engineering_team/gaps/budget.forge`, `src/runtime/warded.rs`, `src/ast.rs`, `tests/warden_events_tests.rs` | Team command above and `bash tests/fixtures/engineering_team/gaps/budget.steps.txt` | The team summary has 6 `by_agent` rows — auditor, coordinator, researcher, reviewer, implementer attempt 1 and implementer attempt 2 — plus `outside_agent`. Reviewer owns all 5 LLM calls (`tokens_in=25`, `tokens_out=15`, confidence p50/min 0.85), cost is $0.00, and implementer attempt 1 owns the one `ward_action`; implementer attempt 2 frames carry `previous_instance_id` of attempt 1, and the `ward_action` carries attempt 1's `instance_id`. Rows plus `outside_agent` (all zero) reconcile to the totals for calls, tokens, cost and warden events, and run confidence is pooled from all samples. Warden actions now publish `WardenRestarted` and `WardenEscalated` (`RESERVED_EVENT_FIELDS` in `src/ast.rs`; published by `src/runtime/warded.rs`; checked by `tests/warden_events_tests.rs`); the limits are best-effort 64-event inbox delivery, no ordering promise between a replacement's `on start` and `WardenRestarted`, and a `terminal: true` event sent just before the run stops, with the run's typed error and exit code authoritative; `docs/forge-reference.md` §12 documents the schema and limits. | #605, #603 |
| `forge run` keeps and restores agent-state storage | language-enforced when storage is opted into | `tests/fixtures/engineering_team/recovery/resume.forge` and `tests/fixtures/engineering_team/gaps/task-board.forge` | `bash tests/fixtures/engineering_team/recovery/resume.steps.txt` and `bash tests/fixtures/engineering_team/gaps/task-board.steps.txt` | With `FORGE_STORAGE_ROOT`, the first `forge run` restores stored send state (`RUN_RESTORED\|objective=O1\|verified=A2\|completions=1\|lifecycle_before=closed`), a second `forge run` restores what the first wrote (`RUN_RESTORED\|objective=X1\|verified=X2\|completions=2\|lifecycle_before=closed`), and the task board survives into a second `forge run` process (`ownership=T1:w1:done`, `ownership=T2:w2:expired`). Without a storage root both `forge run` processes start fresh (`RUN_RESTORED\|objective=\|verified=\|completions=0\|lifecycle_before=waiting`). Limit: restores memory and lifecycle only, checks at system start and handler checkpoints, one storage root per process (#615). | #601 |

## 4. What the language enforced and what the program had to do itself

Enforced by the language or runtime:

- `E150` rejects an unchecked command result in `reason`, `give`, `emit`, a
  memory update, a task call or a template, including through a copied variable
  or a loop iteration; a gate must act on the name bound directly to the result,
  in the iteration that produced it, and `requires` gives no gate credit.
- `E044` rejects a transition without a lifecycle guard; `E045` rejects an
  undeclared edge when the guard is an exact comparison. A guard the checker
  cannot read is accepted with warning `W040` and checked at run time.
- A terminal lifecycle state is accepted on restore, while unknown states stay
  rejected; the checker still warns `W041` when a state has no outgoing edge.
- One ordered inbox per agent, `retire` shutting an agent down, and a system
  exiting when all agents have retired; system output appears in `--json`.
- A warden restarts a crashed agent, escalates on the next failure and
  publishes `WardenRestarted` / `WardenEscalated`; a `max_retries ... then
  escalate` cap ends with one terminal `Escalate` and a retry-limit error. A
  configured run budget stops paid calls with a budget error and a terminal
  budget escalation.
- Opt-in storage restores persistent agent memory and lifecycle state by
  declaration name across `forge run` and `forge send` processes, including
  terminal states.
- `recall` is filtered by `project_id`: another scope does not receive the
  seeded marker.

Left to the program (an author can get any of these wrong):

- Rejecting a late verdict on a superseded revision, per package, before looking
  at the verdict itself.
- Requiring both packages before the objective is verified.
- Rejecting a duplicate closeout with a completion count plus a lifecycle
  comparison, since a failed `requires` cannot publish an event.
- Ordering events from different publishers with acknowledgement events
  (`ProposedAck`, `ObjectiveVerified`); the bus delivers one event to its
  subscribers one at a time, and another agent may publish in between.
- Retrying the right package after a restart, and keeping audit bookkeeping
  consistent with the coordinator's snapshot.
- A claimable task board with first-claim-wins and lease-timer expiry.

## 5. Gaps, ordered by what blocks a real application first

The seven closed gaps (#577, #578, #579, #601, #602, #603 and #605) are no
longer open; their capability rows and remaining limits are in §3 and §6. The
open gaps that remain are:

1. **Warden event delivery is best effort, not durable.** Reproducers:
   `tests/fixtures/engineering_team/recovery/ladder.forge` and
   `tests/fixtures/engineering_team/recovery/retry-cap.forge`. Evidence:
   `src/runtime/warded.rs` publishes `WardenRestarted` and
   `WardenEscalated`; `src/runtime/event_bus.rs` gives each agent a 64-event
   inbox and drops an event published to a full inbox; the terminal
   `WardenEscalated(terminal: true)` is sent just before the run stops.
   Issues: #603 (durable notifications deferred), #607 (inbox overflow
   reporting). Smallest remedy: durable notifications and surfacing dropped
   deliveries; a coordinator in a stopping run may not get to record the
   failure, and the run's typed error and exit code remain the authority.
2. **Knowledge store discards write errors.** Reproducer: none checked in under
   `tests/fixtures/engineering_team/`; see #589 and
   `src/runtime/knowledge_store.rs`. Issue: #589. Smallest remedy: return a
   visible error or warning/trace event from `learn` when the store cannot be
   written.
3. **Cleanup is skipped on early exits, and aborted agents leave no shutdown
   trace.** Reproducer: none checked in under `tests/fixtures/engineering_team/`;
   see #590 and `src/runtime/agent.rs` / `src/runtime/warded.rs`. Issue: #590.
   Smallest remedy: route every agent exit through one cleanup path and trace
   one `AgentShutdown` with a reason for stopped or panicked agents.
4. **Recall has no caller-chosen bound (the runtime applies a fixed
   2,000-token budget), no references and no provenance; a correction leaves
   both versions.** A partial match returns text with reduced confidence; the
   fixture treats anything below `.sure` as a miss, which is application
   handling. Reproducers:
   `tests/fixtures/engineering_team/knowledge/same-scope.forge` and
   `tests/fixtures/engineering_team/knowledge/limit-error.forge.txt`. Issue:
   #604. Smallest remedy: expose entry identity, revision/source and
   supersession, and add the caller-chosen limit to the grammar and runtime.
5. **A `pure` function may `emit`.** Reproducer: none checked in under
    `tests/fixtures/engineering_team/`; see #593 and
    `src/checker/pure_checker.rs`. Issue: #593. Smallest remedy: reject
    `Stmt::Emit` in `pure_checker`.
6. **An agent whose turns return a value while its memory stays unchanged
    is reported stuck, and `nudge` restarts it.** Turns that return nothing do
    not count. Reproducer: none checked in under
    `tests/fixtures/engineering_team/`; the workaround is noted in
    `tests/fixtures/engineering_team/team.forge`, and the behaviour is in
    `src/runtime/agent.rs` and `src/runtime/warded.rs`. Issue: #594. Smallest
    remedy: do not treat unchanged memory alone as stuck, and make `nudge` not
    restart the agent.
7. **Replay with `forge test` still needs a configured mock provider.**
    Reproducers: `tests/fixtures/engineering_team/verification.forge` and
    `tests/fixtures/engineering_team/team.forge`. Issue: #606. Smallest
    remedy: let a fixture whose calls name `provider: mock` select the mock
    provider on replay without an external config or environment variable; the
    proof pins `ET/mock.config.toml` in `FORGE_CONFIG`, so replay does not need
    `FORGE_MOCK=1`.
8. **An inbox holds 64 events, and a dropped event is traced but not reported
    to the warden.** Evidence: `src/runtime/event_bus.rs`. Issue: #607.
    Smallest remedy: surface `event_delivery_failed` to the warden or fail the
    run, and make the capacity configurable.

## 6. Limits of this proof

- **Mock provider only.** Every run pins `ET/mock.config.toml` (mock-only) with
  `FORGE_CONFIG`, except the first budget step which pins `budget.config.toml`
  for the priced mock provider and then reruns the program with the plain mock
  config. All responses are deterministic mock responses. Nothing here shows
  real-model engineering quality, real token savings, latency, or provider
  isolation; there is no network or credential dependency.
- **Remaining limits of the closed gaps.**
  - **Gate:** a result is checked on the name bound to it, in the iteration
    that produces it; `requires` gives no gate credit.
  - **Retry cap:** stops agents best-effort (#613).
  - **Resume:** restores memory and lifecycle only, checks at system start and
    handler checkpoints, one storage root per process (#615).
  - **Budget:** a post-call stop on calls FORGE makes itself; sessions and
    health checks are excluded (#617). A budget error from a detached
    descendant under `fn main` or from an agent re-created by a wake stops the
    run (#623, #624); not covered: an agent woken under `forge serve` after its
    system finished, and agents spawned by pool workers. A `FORGE_CONFIG`
    path that does not exist is ignored (#625).
  - **Trace identity and attribution:** only `forge run`, `forge trace` and
    `forge test` emit run summaries (and traces when requested); `forge agent`,
    `forge send` and generated runtimes (`forge build`) produce neither.
    `previous_instance_id` appears on trace frames, not in `by_agent` summary
    rows. Warden actions publish `WardenRestarted` and `WardenEscalated`
    (`src/runtime/warded.rs`; schema in `src/ast.rs`; checked by
    `tests/warden_events_tests.rs`), so a coordinator can re-dispatch on a
    restart and retire on an escalation as in
    `tests/fixtures/engineering_team/recovery/ladder.forge`. Delivery is best
    effort: the 64-event inbox (`src/runtime/event_bus.rs`) can drop an event,
    no order is guaranteed between a replacement's `on start` and
    `WardenRestarted`, and the terminal `WardenEscalated(terminal: true)` is
    sent just before the run stops, so its handler may not run; the run's
    typed error and exit code remain authoritative (#603, #607). The summary
    still reports only the per-instance `warden_events` count of `ward_action`
    interventions, not these events.
- **One worked example.** Objective `O1`, packages `A`/`B`, revisions
  `A1`/`A2`/`B1`, and synthetic IDs cover one path through the design. The
  record's counts are specific to that path. A passing approval of a superseded
  revision is not exercised: the only superseded revision in this example is
  `A1`, whose check failed, so the two late verdicts rejected as stale are
  failed-check verdicts, not approvals. With the per-package comparison removed,
  those two events are counted as `failed_check`; because a failed check crashes
  the implementer, that negative-control run crashes and escalates the
  implementer without reaching a final record (timeout exit 124).
- **Limits of the application-logic rows.** The task-board example checks
  claims when granting, but it accepts a completion sent by a worker whose
  claim was rejected, so it does not establish safe reassignment. A stronger
  test would race two claims, expire and reassign the grant, reject the old
  holder's late completion, and let only the current grant finish once. The
  checked-in stale-review case repeats a *failed* verdict on the superseded
  revision `A1`; by itself it does not show that a late *positive* approval of
  a superseded revision is rejected.
- **What the record lines prove.** They show that the coordinator and auditor
  observed the same event sequence, that the check command really decided
  `check_passed`, that stale and duplicate rejections were counted, that trace
  LLM usage sums match `data.summary`, that `by_agent` rows plus
  `outside_agent` reconcile to the totals, and that one completion occurred.
  `audit_matches_coordinator=true` is a comparison of
  two reconstructions from the same event stream, not an independent external
  oracle. The record does not prove that every future workflow will produce
  the same counts, nor that recalled text is true; recall is reported by the
  implementer in `Proposed`.
- **Shown by reading the runtime, not by a failing run in this script.**
  `src/tracer.rs` records `prompt_len` only, so marker absence from prompts is
  established from the recorded fixture previews. `src/runtime/event_bus.rs`
  has a 64-event inbox and traces dropped events without reporting them to the
  warden. Replay needing a configured mock provider (`FORGE_MOCK=1` or a
  config such as `ET/mock.config.toml`) is observed from the CLI behaviour
  rather than asserted as a failing check. Issues #589, #590, #593 and
  #594 are recorded from their linked issues and runtime inspection; this
  script has no checked-in reproducer fixtures for them.
- **Fixture observation.** The auditor's record arrives as one multi-line
  `say`, so `data.output` is a single string element and the script compares
  its newline-joined text with the golden file.
- **Replay usage.** `forge test --expect` reports only the matched output in its
  JSON payload and does not expose `data.summary`, so replay usage is checked
  with a separate `forge test --json` run of the same fixtures: the script
  asserts its `data.summary` (`llm_calls=5`, `tokens_in=0`, `tokens_out=0`,
  `cost_usd=0`) and that its output matches the golden file; `--expect` itself
  is asserted by the `team:replay` check.

## 7. Recommendation

- **Deterministic verification gate.** Usable now for direct checks, aliases,
  task parameters, templates and loop results (`E150` enforces it); a result is
  checked on the name bound to it, in the iteration that produces it, and
  `requires` gives no gate credit. The gate proves that the result was
  inspected, not that the failure branch is honest (`gaps/gate-branch.forge`
  remains application logic).
- **Lifecycle and verification bookkeeping.** Usable now with application-owned
  checks for stale revisions, both-package verification and duplicate closeout;
  the runtime enforces guards and edges but not those policies.
- **Recovery and retries.** Usable now for the `on crash: restart ... after N:
  escalate` ladder, normal shutdown and `max_retries ... then escalate`, which
  ends with a retry-limit error; stopping agents is best-effort (#613).
- **Persistence and resume.** Usable now with opt-in storage
  (`FORGE_STORAGE_ROOT` or a configured `[storage] root`) for `forge run` and
  `forge send`, including terminal lifecycle states and task-board state. It
  restores memory and lifecycle only, checks at system start and handler
  checkpoints, and allows one storage root per process (#615). Without storage,
  every run stays fresh.
- **Knowledge recall.** Usable now as a single-store, single-process filter for
  separate `project_id` scopes, with care: scope is self-declared, not access
  control, corrections return both versions, recall has no bound or provenance,
  and write errors are silent (#589). Keep private scopes isolated outside the
  store until those gaps are addressed.
- **Cost, confidence and supervision.** Run summaries are usable for mock-run
  totals, pooled confidence and per-agent/per-attempt attribution (`by_agent`
  rows plus `outside_agent` reconcile to the totals). A configured budget stops
  the run as a post-call stop on calls FORGE makes itself; sessions and health
  checks are excluded (#617). Warden outcomes are observable through
  `WardenRestarted` and `WardenEscalated` (`src/ast.rs`,
  `src/runtime/warded.rs`, `tests/warden_events_tests.rs`,
  `docs/forge-reference.md` §12): a coordinator can re-dispatch on a restart
  and retire on an escalation, as in
  `tests/fixtures/engineering_team/recovery/ladder.forge`. Delivery is best
  effort (64-event inbox in `src/runtime/event_bus.rs`, and the terminal event
  may not reach a handler); the run's typed error and exit code remain the
  authority, and durable notifications remain open (#603, #607).
- **Overall path for a small team.** Usable now for a proof-of-concept team
  orchestration or a real application with deterministic gate strictness,
  terminal retry caps, opt-in storage/resume, observable warden events and a
  shared run budget, within the stated limits. The remaining adoption blockers
  are knowledge provenance and bounds (#604), durable warden notifications
  with best-effort delivery limits (#603, `src/runtime/warded.rs`,
  `src/runtime/event_bus.rs`, `docs/forge-reference.md` §12), replay
  configuration (#606) and inbox overflow reporting (#607).
