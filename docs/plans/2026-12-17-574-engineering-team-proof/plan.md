---
issue: 574
base: origin/development
integration_branch: feature/574-engineering-team-proof
---

# Plan — #574 multi-agent engineering workflow proof, written in FORGE

## Goal

An executable answer to: can FORGE coordinate a small engineering team, verify its work and reuse
a prior finding without copying it into every prompt, and which runtime gaps block a real
application. The proof is written in FORGE and checked through the `forge` CLI.

## Non-goals

No Rust harness. No new syntax. No provider, GitHub, server or network use. No fix for #577,
#578, #579 (they appear as gap reproducers). No claim that a mock run shows engineering quality,
production isolation or token savings.

## Prerequisites (merged before the integrated proof is accepted)

| Issue | State |
|---|---|
| #545 start order | merged (#551) |
| #550 system output in the run record | PR #580, in review |
| #575 one ordered inbox per agent | PR #581, in review |
| #576 retire shuts an agent down | PR #581, in review |

Slices 2 and 4 do not depend on them.

## Decisions

| # | Point | Decision | Reason |
|---|---|---|---|
| 1 | Number of slices | 5, with no shared files | Each slice is reviewable alone |
| 2 | What prints the result | Only the auditor prints; it counts real `Completed` events, never deduplicates, and compares itself with the coordinator's snapshot | A deduplicating auditor would hide a second completion |
| 3 | Termination | `Shutdown` event, all retire, and exit 0 is itself asserted | A timeout only catches hangs (#576) |
| 4 | Ordering | Request/reply acknowledgements between different publishers | #575 orders one agent's inbox; it says nothing about two publishers racing |
| 5 | Failed deterministic check | Checked-in revision files and a command that inspects the selected file | The check then depends on the revision, which a stale-revision review needs |
| 6 | Crash injection | Record the rejection first, crash in a separate handler; the first `Ready` is attempt 1, a later `Ready` is a retry | Events emitted by a handler that then crashes are not reliable |
| 7 | Coordinator resume | Reported as **blocked**; `forge send` probes are not end-to-end resume and no shell state machine bridges it | `forge run` opens no storage (`src/runtime/executor.rs:1096`) |
| 8 | Cost evidence | Fresh mock run for tokens; replay separately, expecting zero; summed trace usage is reconciled with `data.summary` and any difference is reported as a gap | Replay returns zero usage by design (`src/llm/fixtures.rs:274`); a system run may not forward its cost tracker |
| 9 | Marker absent from worker prompt | Use the recorded fixture's prompt preview, prompts under 120 chars | The trace has only `prompt_len` (`src/tracer.rs:194`) |
| 10 | Fix #578 here | No; it is a gap reproducer | Scope is the two blockers |
| 11 | Paths | `tests/fixtures/engineering_team/`, script `scripts/proof-engineering-team.sh` | Names say what, not which ticket |
| 12 | Startup delivery and final output | Slice 1 asserts emitter-before-subscriber delivery and non-empty `--json` `data.output` | Issue, Recovery criterion |
| 13 | Budget exhaustion | `gaps/budget.forge` in slice 3 | Issue, Cost criterion |
| 14 | Intentional parse error | Kept as `limit-error.forge.txt`, outside the valid corpus; the script copies it to a temporary `.forge` and asserts the parse diagnostic | The example gate parses every checked-in `.forge` before it reads `check = "error"` (`tests/example_validation_tests.rs:280`) |
| 15 | Replay versus direct run | Programs with no provider call are checked with `forge run --json` and an output comparison; `forge test --expect` is used only where the slice owns a fixtures file | `forge test` rejects a missing fixtures file before it runs (`src/main.rs:812`) |
| 16 | Knowledge reuse must be observable | The final record states whether package A's worker received the seeded finding; a run without the seed must print a different record | A team that never recalls anything would otherwise pass |

## Frozen contract (all slices)

Directory `tests/fixtures/engineering_team/` (written `ET/` below). Synthetic IDs: objective `O1`,
packages `A`, `B`, revisions `A1`, `A2`, `B1`.

Events, each carrying `objective` and where relevant `package`, `attempt`, `revision`:
`Work`, `Ready`, `Proposed`, `ProposedAck`, `Reviewed(check_passed, reviewer_sure)`, `Verified`,
`Rejected(reason)`, `CloseoutRequested`, `Completed`, `Snapshot`, `Shutdown`.

Coordinator lifecycle `ObjectivePhase`: `open -> reviewing`, `reviewing -> verified`,
`verified -> completed`. Every transition handler has an exact `requires lifecycle == <state>`.

Final record, printed only by the auditor (golden file `ET/team.expected.txt`), after
`ET/knowledge/seed.forge` has run in an earlier process:

```text
objective=O1
attempts=A:2,B:1
verified=A:A2,B:B1
rejected=stale:2,failed_check:1,duplicate:1
completions=1
recalled=A:yes,B:no
audit_matches_coordinator=true
```

Without the seed the record must read `recalled=A:no,B:no` (`ET/team.noseed.expected.txt`).

Knowledge: store path `ks` relative to the working directory, scopes `pkg-a` and `pkg-b`, markers
`ZX-MARKER-574` (in `pkg-a`) and `ZX-OTHER-574` (in `pkg-b`). Shutdown: every subscriber has an `on Shutdown` handler that only retires.

## Slices

| # | Owns | Contract | Depends on | Risk |
|---|---|---|---|---|
| 1 Integrated workflow | `ET/team.forge`, `ET/artifacts/{A1,A2,B1}.txt`, `ET/team.expected.txt`, `ET/team.noseed.expected.txt`, `ET/team.forge.fixtures.json` | The worked example end to end: A1 fails its check with a sure reviewer; crash once, retry as attempt 2; stale A1 approval twice; A2 and B1 verified; closeout twice; package A's worker recalls the seeded finding; auditor prints the record; all retire; exit 0 | #550, #575, #576 merged; slice 4 merged | high |
| 2 Verification boundaries | `ET/verification.forge`, `ET/verification.expected.txt`, `ET/verification.forge.fixtures.json` (only if it calls a provider); `ET/errors/{unchecked-command,illegal-transition,unguarded-transition}.forge`; `ET/gaps/gate-{alias,parameter,template,branch}.forge` + expected | E150, E045, E044 are compile errors; three #577 shapes (alias, parameter, template) compile and carry a failed command's output into a `reason` prompt, returning `verified`; one program checks the result but its failing branch still returns `verified` (application logic) | none | low |
| 3 Recovery, persistence, budget, task board | `ET/recovery/{ladder,retry-cap,resume}.forge`, `ET/gaps/{budget,task-board}.forge` + expected | Ladder: Restart then Escalate. Retry cap: #579, with positive evidence of repeated probing. Resume: `forge send` keeps non-terminal state, loses terminal state (#578); `forge run` keeps nothing. Budget: a configured limit is exceeded and nothing happens. Task board: one agent holds tasks, two workers claim, the first claim owns and the second is rejected; the notes state what cannot be expressed (durability under `forge run`, claim expiry) | #575, #576 merged | high |
| 4 Knowledge | `ET/knowledge/{seed,recall,other-scope,same-scope}.forge` + expected, `ET/knowledge/limit-error.forge.txt` | Seed in one process, recall in another; other scope sees nothing; a correction leaves both versions; declaring the other `project_id` reads it (filter, not access control); bounded recall is a parse error | none | low |
| 5 Reproduction and report | `scripts/proof-engineering-team.sh`, `ET/mock.config.toml`, `examples/validation.toml`, `docs/proofs/574-engineering-team.md`, `CHANGELOG.md`, `roadmap.md` | One command runs everything twice in separate temp roots and compares stable records; runs the no-seed control and the parse-error fixture; reconciles trace usage with `data.summary`; capability matrix; gap ranking; adoption recommendation per path | slices 1–4 | low |

Each slice is reviewed independently before it is integrated.

## Acceptance commands

```bash
# per slice (paths expanded in each issue)
forge check <file>                                   # exit 0, or the expected diagnostic
FORGE_MOCK=1 forge run <file> --json                 # deterministic programs: compare data.output with <name>.expected.txt
FORGE_MOCK=1 forge test ET/<name>.forge --expect ET/<name>.expected.txt   # only where <name>.forge.fixtures.json is owned
FORGE_MOCK=1 FORGE_TRACE=1 forge run ET/team.forge --json    # exit 0, no timeout
cp ET/knowledge/limit-error.forge.txt "$TMP/limit-error.forge" && forge check "$TMP/limit-error.forge"   # parse error expected

# integrated candidate
bash scripts/proof-engineering-team.sh               # passes twice; fails when one expected count is edited
bash scripts/check-forge-examples.sh
cargo test && cargo fmt --check && cargo clippy --all-targets -- -D warnings
```

Every new `.forge` gets an `examples/validation.toml` case, appended by the slice that adds the
file (the example gate fails on an unlisted fixture); slice 5 checks the list is complete. Bypass programs are `check = "ok"`;
only real diagnostics are `check = "error"`. Stateful and intentionally non-terminating probes get
checker coverage there and run only through the script. Real-LLM validation is skipped on purpose.

## Gaps to propose after the proof (ranked: correctness, isolation, operator effort)

1. #578 terminal state lost on restore — accept any declared state.
2. #577 gate bypass — carry command provenance through binds, arguments and templates.
3. #579 `then escalate` never terminates — one terminal escalation at the cap.
4. `forge run` has no storage — wire existing storage for `memory persistent` agents.
5. A corrected lesson does not supersede — expose entry identity, explicit supersession.
6. Budget not enforced — connect the parsed limit to dispatch.
7. `serve` shares one knowledge store; scope is self-declared — keep per-agent scoped handles.
8. A coordinator cannot observe warden outcomes — publish restart and escalation as events.
9. No agent or attempt attribution in traces and `--json` — bind agent identity on every call.
10. `recall` has no bound or references — expose entry records and a caller-chosen limit.
11. No shared, durable task board with claims — to be sized from the slice 3 reproducer.

Items 4–11 become design issues with their reproducer. Grammar and naming stay with the owner.

## Strongest reason this fails

The driver and the auditor could agree because both encode the expected story. Mitigations: real
command exit codes, real warden interventions counted from the trace, completion counted from
events, process exit status asserted, cross-process observations for knowledge and resume, and
negative controls in the script (edit one expected count, or omit the seed; the run must fail).

## As built: differences from the frozen contract

| Planned | Built | Why |
|---|---|---|
| `Rejected(reason)` | `Rejected(cause)` | `reason` is a reserved keyword and cannot be an event field |
| Lifecycle ends at `completed` | Extra self-loop `completed -> completed` | A terminal state raises W041, and the fixture must pass `forge check` cleanly |
| The lifecycle guard rejects the second closeout | A completion count plus a lifecycle comparison rejects it; the guarded transition is in its own handler | A failed `requires` cannot publish an event (#593) |
| Events as listed | One more event, `ObjectiveVerified`, published after the coordinator becomes verified; closeout is triggered by it | The bus delivers one event to its subscribers one at a time, so a reply could arrive before the publisher handled its own event |
| Stale approval of `A1`, twice | Two late verdicts on `A1`, delivered after `A2` became current for package A; the coordinator keeps one current revision per package | `A1` fails its check, so the late verdicts are not approvals. A passing approval of a superseded revision is not exercised |
| The marker never reaches the worker | The finding travels in package A's `Work` event and the implementer reports receiving it; it never enters a `reason` prompt | Decision 16 needs the worker to receive the finding |
| Goldens enforced by the slices | Enforced by `scripts/proof-engineering-team.sh` and the per-probe `*.steps.txt` scripts | The example gate checks that a program runs, not what it prints |
