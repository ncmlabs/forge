# Engineering-team proof (#574)

This report records what FORGE can and cannot do today for a small engineering
team, using the checked-in fixtures under `tests/fixtures/engineering_team/`.
It is a mock-provider proof, not a benchmark of engineering quality.

## 1. How to reproduce

Prerequisites: a checkout of this repository, a Rust toolchain capable of
building the CLI, `bash`, `python3` 3.11 or newer (for `tomllib` in the budget
probe), and coreutils `timeout`. Build once with `cargo build`, then run from
the repository root:

```bash
bash scripts/proof-engineering-team.sh
```

The script needs no network and no provider credentials: it sets
`FORGE_MOCK=1` itself and unsets `FORGE_BUDGET` (as well as ambient
`FORGE_CONFIG`, `FORGE_PROVIDER` and `FORGE_TRACE`). It runs every check twice,
each pass in fresh temporary directories that are removed on exit, and compares
the two passes' observations. It prints one `ok <name>` or `FAIL <name>` line
per check and exits non-zero with the failed check named on any mismatch.
`ET_DIR=<dir>` points it at a copy of the fixture directory; the default is the
checked-in path. The 45-second `recovery/retry-cap.steps.txt` check runs in the
first pass only, and the second pass prints the corresponding skip line.

Expected last line:

```text
PROOF OK (92 checks, 2 passes)
```

Observed run time: about 57 seconds on this checkout (about 45 seconds of that
is the retry-cap timeout).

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
3. `A2` passes the check; during the package-B cycle the reviewer re-asserts
   its approval of `A2` twice, after `B1` has become the current revision,
   and both are rejected as `stale` by an explicit revision comparison. `B1` passes, and the objective becomes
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
| A failed deterministic check keeps the outcome unverified even when the reviewer is sure | language-enforced that the result is checked; the honest branch is application logic (see `gaps/gate-branch.forge`) | `tests/fixtures/engineering_team/verification.forge` | `FORGE_MOCK=1 forge run tests/fixtures/engineering_team/verification.forge --json` | `check failed + reviewer sure -> unverified`; `check passed + reviewer sure -> verified` | #484 |
| Transitions need an exact lifecycle guard and a declared edge | language-enforced | `tests/fixtures/engineering_team/errors/unguarded-transition.forge` and `tests/fixtures/engineering_team/errors/illegal-transition.forge` | `forge check` on both files | Exit 1: `E044` unguarded transition and `E045` illegal `reviewing -> completed` | — |
| Ordered inbox, retire/shutdown and system output in `--json` | language-enforced | `tests/fixtures/engineering_team/team.forge` | `FORGE_MOCK=1 FORGE_TRACE=1 forge run tests/fixtures/engineering_team/team.forge --json` from a temp cwd containing `artifacts/` and a seeded `ks` store | Exit 0; record in `data.output`; all agents retire and the system exits; trace has one warden Restart, zero `subscriber disconnected`, zero `channel full` | #575, #576, #550 |
| Restart on first crash, then escalation on the ladder | language-enforced | `tests/fixtures/engineering_team/recovery/ladder.forge` | `bash tests/fixtures/engineering_team/recovery/ladder.steps.txt` | Exit 0; `crash_restart=1`, `crash_escalate=1`, `subscriber_disconnected=0` | — |
| Recall is filtered by `project_id` | language-enforced | `tests/fixtures/engineering_team/knowledge/other-scope.forge` and `tests/fixtures/engineering_team/knowledge/recall.forge` | `FORGE_MOCK=1 forge run tests/fixtures/engineering_team/knowledge/recall.forge --json` after seeding | Package A recall: `marker=yes`, `other=no`; package B recall: `own=yes`, `marker=no` | — |
| Approval of a superseded revision is rejected | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `rejected=stale:2`; both re-assertions of the `A2` approval, made after `B1` became current, are turned away by explicit revision comparison | — |
| Both packages must be verified before the objective is verified | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `verified=A:A2,B:B1`; objective advances only once both packages are recorded verified | — |
| Duplicate closeout is rejected | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `completions=1`, `duplicate:1`; explicit completion count plus lifecycle comparison, because a failed `requires` cannot publish an event | — |
| Cross-publisher ordering and audit bookkeeping | application logic | `tests/fixtures/engineering_team/team.forge` | Team command above | `ProposedAck` and `ObjectiveVerified` acknowledgements order the exchange; `audit_matches_coordinator=true`; `attempts=A:2,B:1` | — |
| Claimable task board with first-claim-wins and lease expiry | application logic | `tests/fixtures/engineering_team/gaps/task-board.forge` | `bash tests/fixtures/engineering_team/gaps/task-board.steps.txt` | Exit 0; `T1` granted to `w1`, rejected for `w2`, then done; `T2` granted to `w2` and its lease expires | — |
| Gate bypass through alias, parameter and template | gap | `tests/fixtures/engineering_team/gaps/gate-alias.forge`, `tests/fixtures/engineering_team/gaps/gate-parameter.forge` and `tests/fixtures/engineering_team/gaps/gate-template.forge` | `FORGE_MOCK=1 forge run <file> --json` and `forge test <file> --expect <expected>` | `forge check` exits 0 for all three; each run prints `verified` despite the failed command | #577 |
| Terminal lifecycle state is dropped on restore | gap | `tests/fixtures/engineering_team/recovery/resume.forge` | `forge check tests/fixtures/engineering_team/recovery/resume.forge` and `bash tests/fixtures/engineering_team/recovery/resume.steps.txt` | Check exits 2 with only `W041`; transcript reports `lifecycle_before=waiting` after `CLOSED` and allows `OPENED\|objective=O2`; only the memory guard reports `ALREADY_COMPLETED\|completions=1` | #578 |
| `max_retries ... then escalate` terminates | gap | `tests/fixtures/engineering_team/recovery/retry-cap.forge` | `bash tests/fixtures/engineering_team/recovery/retry-cap.steps.txt` | `exit=124` (killed by timeout); `restarts_before_the_trip=2`, `terminal_escalations=0`, `probe_cycles_started=3`, `probes_died_retrying=2` | #579 |
| Configured budget is enforced | gap | `tests/fixtures/engineering_team/gaps/budget.forge` and `tests/fixtures/engineering_team/gaps/budget.config.toml` | `bash tests/fixtures/engineering_team/gaps/budget.steps.txt` | Exit 0; `cost_usd=0.08399999886751175` against `limit_usd=0.001` (`over_limit=yes`); `warden_events=0`, `budget_actions=0` | none filed |
| Recall has a caller-chosen bound | gap | `tests/fixtures/engineering_team/knowledge/limit-error.forge.txt` | Copy to a temporary `.forge` file and `forge check` | Exit 1 with `E001` parse error at `recall "{q}" limit 2` | none filed |
| Corrected knowledge supersedes the old entry and scope is access control | gap | `tests/fixtures/engineering_team/knowledge/same-scope.forge` | `FORGE_MOCK=1 forge run tests/fixtures/engineering_team/knowledge/same-scope.forge --json` | `supersede=none` (both the original and corrected text are returned); `scope=filter` (`project_id` is self-declared, not access control) | none filed |
| Cost, confidence and warden actions are attributable per role and attempt | gap | `tests/fixtures/engineering_team/team.forge` and `tests/fixtures/engineering_team/gaps/budget.forge` | Team command above and `bash tests/fixtures/engineering_team/gaps/budget.steps.txt` | Summary exposes `cost_usd`, `duration_ms`, `llm_calls`, `tokens_in`, `tokens_out` and confidence min/p50; trace carries `prompt_len` only, no agent instance identity or per-agent cost; warden actions are trace-only | none filed |
| `forge run` keeps agent-state storage | gap | `tests/fixtures/engineering_team/recovery/resume.forge` and `tests/fixtures/engineering_team/gaps/task-board.forge` | `bash tests/fixtures/engineering_team/recovery/resume.steps.txt` and `bash tests/fixtures/engineering_team/gaps/task-board.steps.txt` | `forge run` restores nothing and writes nothing (`RUN_RESTORED\|objective=\|verified=\|completions=0\|lifecycle_before=waiting` on both runs); the task board and its lease timer live only in-process | none filed |

## 4. What the language enforced and what the program had to do itself

Enforced by the language or runtime:

- `E150` rejects direct use of an unchecked command result in `reason`, `give`
  or `emit`.
- `E044` rejects a transition without an exact lifecycle guard; `E045` rejects
  an undeclared transition edge.
- One ordered inbox per agent, `retire` shutting an agent down, and a system
  exiting when all agents have retired; system output appears in `--json`.
- A warden restarts a crashed agent and escalates on the next failure.
- `recall` is filtered by `project_id`: another scope does not receive the
  seeded marker.

Left to the program (an author can get any of these wrong):

- Rejecting an approval for a superseded revision by an explicit revision
  comparison.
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

1. **Gate bypass through alias, parameter or template.** Reproducers:
   `tests/fixtures/engineering_team/gaps/gate-alias.forge`,
   `tests/fixtures/engineering_team/gaps/gate-parameter.forge`,
   `tests/fixtures/engineering_team/gaps/gate-template.forge`. Issue: #577.
   Smallest remedy: propagate unchecked-command taint through binds, call
   arguments and templates in the command-gate checker. A checked result with a
   dishonest branch (`tests/fixtures/engineering_team/gaps/gate-branch.forge`)
   remains application logic.
2. **Terminal lifecycle state dropped on restore.** Reproducer:
   `tests/fixtures/engineering_team/recovery/resume.forge`. Issue: #578.
   Smallest remedy: accept every declared state, including terminal ones, when
   restoring a lifecycle. The checker already warns `W041` on exactly that kind
   of state.
3. **`max_retries ... then escalate` never ends.** Reproducer:
   `tests/fixtures/engineering_team/recovery/retry-cap.forge`. Issue: #579.
   Smallest remedy: emit one terminal `Escalate` warden action at the cap and
   end the run instead of probing the half-open circuit forever.
4. **`forge run` opens no agent-state storage.** Reproducers:
   `tests/fixtures/engineering_team/recovery/resume.forge`,
   `tests/fixtures/engineering_team/gaps/task-board.forge`. Issue: none filed.
   Smallest remedy: wire the existing storage into `forge run` for
   `memory persistent` agents, lifecycle state and task-board state.
5. **A configured budget is parsed and never enforced.** Reproducer:
   `tests/fixtures/engineering_team/gaps/budget.forge` with
   `tests/fixtures/engineering_team/gaps/budget.config.toml`. Issue: none
   filed. Smallest remedy: connect `[llm.budget]` `max_cost_usd` to dispatch,
   either refusing calls or publishing a budget failure the warden's
   `on budget` can handle.
6. **Warden actions are trace-only.** Reproducers:
   `tests/fixtures/engineering_team/team.forge` and
   `tests/fixtures/engineering_team/recovery/ladder.forge`. Issue: none filed.
   Smallest remedy: publish restart and escalation outcomes as events so a
   coordinator can observe them; today a package that can never pass ends
   without a record and has to be ended from outside.
7. **Knowledge store discards write errors.** Reproducer: none checked in under
   `tests/fixtures/engineering_team/`; see #589 and
   `src/runtime/knowledge_store.rs`. Issue: #589. Smallest remedy: return a
   visible error or warning/trace event from `learn` when the store cannot be
   written.
8. **Cleanup is skipped on early exits, and aborted agents leave no shutdown
   trace.** Reproducer: none checked in under `tests/fixtures/engineering_team/`;
   see #590 and `src/runtime/agent.rs` / `src/runtime/warded.rs`. Issue: #590.
   Smallest remedy: route every agent exit through one cleanup path and trace
   one `AgentShutdown` with a reason for stopped or panicked agents.
9. **Recall has no bound, references or provenance; a correction leaves both
   versions; a low-confidence recall reads as "nothing found".** Reproducers:
   `tests/fixtures/engineering_team/knowledge/same-scope.forge` and
   `tests/fixtures/engineering_team/knowledge/limit-error.forge.txt`. Issue:
   none filed. Smallest remedy: expose entry identity, revision/source and
   supersession, add the caller-chosen limit to the grammar and runtime, and
   distinguish a miss from low confidence.
10. **A `pure` function may `emit`.** Reproducer: none checked in under
    `tests/fixtures/engineering_team/`; see #593 and
    `src/checker/pure_checker.rs`. Issue: #593. Smallest remedy: reject
    `Stmt::Emit` in `pure_checker`.
11. **An idle agent with unchanged memory is reported stuck, and `nudge`
    restarts it.** Reproducer: none checked in under
    `tests/fixtures/engineering_team/`; the workaround is noted in
    `tests/fixtures/engineering_team/team.forge`, and the behaviour is in
    `src/runtime/agent.rs` and `src/runtime/warded.rs`. Issue: #594. Smallest
    remedy: do not treat unchanged memory alone as stuck, and make `nudge` not
    restart the agent.
12. **Trace events do not carry agent instance identity or per-agent cost.**
    Evidence: the trace from `tests/fixtures/engineering_team/team.forge` and
    `tests/fixtures/engineering_team/team.forge.fixtures.json`; `prompt_len` is
    recorded, not prompt content, so "marker not in prompt" is shown from the
    recorded fixture previews. Issue: none filed. Smallest remedy: bind agent
    instance and attempt identity, plus cost, to LLM trace events and the run
    summary.
13. **Replay with `forge test` still needs `FORGE_MOCK=1` or a config.**
    Reproducers: `tests/fixtures/engineering_team/verification.forge` and
    `tests/fixtures/engineering_team/team.forge`. Issue: none filed. Smallest
    remedy: let a fixture whose calls name `provider: mock` select the mock
    provider on replay without an environment variable.
14. **An inbox holds 64 events, and a dropped event is traced but not reported
    to the warden.** Evidence: `src/runtime/event_bus.rs`. Issue: none filed.
    Smallest remedy: surface `event_delivery_failed` to the warden or fail the
    run, and make the capacity configurable.
15. **A wrong guard reports `E045` and hides `E044`.** Evidence:
    `src/checker/states_checker.rs`,
    `tests/fixtures/engineering_team/errors/illegal-transition.forge` and
    `tests/fixtures/engineering_team/errors/unguarded-transition.forge`. Issue:
    none filed. Smallest remedy: distinguish a missing/incorrect lifecycle
    guard from an undeclared edge in the diagnostic.

## 6. Limits of this proof

- **Mock provider only.** Every run uses `FORGE_MOCK=1` with deterministic
  responses. Nothing here shows real-model engineering quality, real token
  savings, latency, or provider isolation; there is no network or credential
  dependency.
- **One worked example.** Objective `O1`, packages `A`/`B`, revisions
  `A1`/`A2`/`B1`, and synthetic IDs cover one path through the design. The
  record's counts are specific to that path.
- **What the record lines prove.** They show that the coordinator and auditor
  observed the same event sequence, that the check command really decided
  `check_passed`, that stale and duplicate rejections were counted, and that
  one completion occurred. `audit_matches_coordinator=true` is a comparison of
  two reconstructions from the same event stream, not an independent external
  oracle. The record does not prove that every future workflow will produce
  the same counts, nor that recalled text is true; recall is reported by the
  implementer in `Proposed`.
- **Shown by reading the runtime, not by a failing run in this script.**
  `src/tracer.rs` records `prompt_len` only, so marker absence from prompts is
  established from the recorded fixture previews. `src/runtime/event_bus.rs`
  has a 64-event inbox and traces dropped events without reporting them to the
  warden. Replay needing `FORGE_MOCK=1` or a config, and a wrong guard
  reporting `E045` instead of `E044`, are observed from the CLI/checker
  behaviour rather than asserted as failing checks. Issues #589, #590, #593 and
  #594 are recorded from their linked issues and runtime inspection; this
  script has no checked-in reproducer fixtures for them.
- **Fixture observation.** The auditor's record arrives as one multi-line
  `say`, so `data.output` is a single string element and the script compares
  its newline-joined text with the golden file.

## 7. Recommendation

- **Deterministic verification gate.** Usable now when the command result is
  inspected directly with an honest failure branch (`E150` enforces that).
  Usable with care only if the result is copied into a variable, passed through
  a task parameter or interpolated into a template: wait for #577 before
  relying on that path for a false-verification guard.
- **Lifecycle and verification bookkeeping.** Usable now with application-owned
  checks for stale revisions, both-package verification and duplicate closeout;
  the runtime enforces guards and edges but not those policies.
- **Recovery and retries.** Usable now for the `on crash: restart ... after N:
  escalate` ladder and normal shutdown. Wait for #579 before using
  `max_retries ... then escalate`. For persistence across processes, wait for
  #578; do not rely on `forge run` to retain memory, lifecycle or task-board
  state.
- **Knowledge recall.** Usable now as a single-store, single-process filter for
  separate `project_id` scopes, with care: scope is self-declared, not access
  control, corrections return both versions, recall has no bound or provenance,
  and write errors are silent (#589). Keep private scopes isolated outside the
  store until those gaps are addressed.
- **Cost, confidence and supervision.** Run summaries are usable for mock-run
  totals and confidence. Treat per-agent/per-attempt attribution as
  unavailable, budget enforcement as absent (no issue filed yet), and warden
  outcomes as trace-only: a coordinator can rely on recovery happening, but
  not on observing or recording the escalation.
- **Overall path for a small team.** Usable now for a proof-of-concept team
  orchestration with deterministic checks and application-owned state; wait
  for #577, #578, #579 and the storage/knowledge gaps before adopting those
  paths for a real application that must not present a false verification or
  lose durable state.
