---
issues: [577, 578, 579, 601, 602]
base: origin/development @ 899e880
integration_branch: feature/577-adoption-blockers
changes: [A, B, C, D, E, F]
---

# Plan — fix the four adoption blockers found by the #574 proof

## Goal

The #574 proof (`docs/proofs/574-engineering-team.md`) names four gaps that block an unattended
multi-agent application under its adoption rule: a false verification (#577), an unbounded retry
(#579), no resume (#601, with #578) and unbounded spend (#602). This plan closes them with the
existing language surface. **No grammar change, no new keyword, no new dependency.**

## Non-goals

Warden actions as events (#603), recall changes (#604), trace attribution (#605), replay provider
(#606), inbox overflow (#607), per-agent or token budgets, durable timers, recovery from the middle
of a handler, any UI.

## Decisions

| # | Point | Options considered | Decision | Why | Dissent / limit kept |
|---|---|---|---|---|---|
| 2 | #577 what propagates | Name-level rule documented as insufficient / propagate through local expressions | Unchecked-ness follows the **command origin** through binds, field reads, parentheses, templates and, coarsely, constructors and collections (reusing the existing expression walker) | Principle I: an oracle must not overrule a failed check through a rename | No field-sensitive collection analysis, no memory provenance. The analysis evaluates every expression form and every binding site and iterates loops to a fixed point |
| 3 | #577 task boundary | Interprocedural summaries / reject at the call site | An unchecked value as a task or function **argument is E150 at the call site** | Closes parameter laundering without callee analysis | A helper that only logs its argument now needs the gate first; `say x.stdout` stays allowed |
| 4 | #577 what clears | Any mention / dispatch on the result | Dispatch on `.success` or `.exit_code` (or the supported confidence dispatch) **on a name bound directly to one command result** clears that origin and every alias derived from it. Revised after review: a gate through an alias (`r2 = r; if r2.success`) and a gate on a name that may hold several results clear nothing, because both proved unsound in review; sound over permissive. Refined again after a second review and a root-cause diagnosis (approved by the language owner, 2026-12-20): values carry *may* provenance and a separate *must* identity; only a small set of plain dispatch forms gate; a result produced in a loop must be checked in the iteration that produces it; a `requires` condition gives no gate credit; bindings follow the runtime's real scoping (loop variables, pattern names and `_pipe` are not local). A rendered template never carries the gate: `when report.sure` does not bless a command interpolated into `report`. Branches join conservatively | Keeps the documented gate convention; closes the template bypass | `gaps/gate-branch.forge` (checked result, dishonest branch) stays application logic |
| 5 | #579 what the trip does | Remove the clause / bounded half-open probe / terminal escalation | At the existing rolling-window threshold: **one terminal `Escalate` action, the supervision group stops, the run ends with a typed retry-limit error**. Automatic half-open recovery is removed from this path | The syntax says `then escalate`; nothing declares a probe (Principles I, V) | `after N: escalate` ladder behaviour is unchanged |
| 6 | #579 run result | Exit 0 with a warning / error | `forge run`: runtime-error envelope, **exit 1**, output and usage summary preserved; remaining system work is stopped. `serve`: the agent system terminates and keeps its degraded snapshot, the HTTP server stays up, no silent recovery | A run that gave up must not report success | — |
| 7 | #579 seam | Return the error from the warded runtime only | `SystemRuntime` must **await finished warden handles** and propagate their result; today it drops them (`src/runtime/system.rs:669`), so an error would be invisible. Cleanup (tasks, subscriptions, timers) precedes the return | Without this the fix is not observable | — |
| 8 | #579 threshold | — | Keep today's convention: the Nth failure in the window trips. `max_retries 2`: one restart, escalation on the second failure. Zero means no retry. Tested for 0, 1, 2 and window expiry | No behaviour change beyond the trip | — |
| 9 | #601 opt-in or default | Default-on for `memory persistent` / opt-in | **Opt-in**: storage opens under `forge run` only with a non-empty `FORGE_STORAGE_ROOT` or a configured `[storage].root`, through the same helper as `forge send`. A `memory persistent` agent run without it gets one clear warning | Existing runs and tests stay fresh and deterministic (IV); state is keyed by declaration name, so default-on would share state silently | Default-on needs a separate decision on storage identity |
| 10 | #601 wiring | `with_storage` in `main.rs` only | Forward storage **CLI → TaskExecutor → SystemRuntime → supervised and unsupervised agents → restarts and children**, single-file and manifest; `TaskExecutor::run()`'s system branch does not forward it today | The wiring rule | — |
| 11 | #601 scope | — | Restores agent memory and lifecycle at handler completion and at retirement (verify `transition` then `retire`). Storage errors surface. **Not** restored: instruction position, inbox contents, lease timers | Honest limits | Stated in the reference and the report |
| 12 | #578 | Change the signature / extend the graph | Destination-only states enter the state graph with an empty edge list, so `set_current("closed")` succeeds; unknown states stay rejected | Smallest change, no API change | — |
| 13 | #602 when | Predictive refusal / stop after crossing | **Post-call stop**: before dispatch, refuse if the shared budget is exhausted; after a response, record and trace the usage, then fail with a typed budget error before the result is published or tool calls run | Cost is known only after a call | Not an exact ceiling: the crossing call and already admitted concurrent calls are charged. Stated in the reference |
| 14 | #602 scope | Per agent / per run | One **shared run budget** on the existing `CostTracker`, across agents, tasks, pools, skills, embeddings and restarts; exhaustion latches. `try/or`, pool strategies and provider fallback must not turn it into success. Only `max_cost_usd` is enforced; `max_total_tokens` stays unenforced and is documented so | Smallest correct unit (III) | Per-agent budgets later |
| 15 | #602 result | — | No warden: runtime-error envelope, **exit 1**. With a warden: classified once as `budget` (not also `crash`); an exhausted global budget **escalates and terminates** even if the policy says `downgrade` or `restart`, and the trace names the action really taken | A restart against an exhausted budget would loop | Approved by the language owner, 2026-12-20 |
| 16 | #602 limits | — | Finite, non-negative limits only; zero disables paid dispatch; zero-cost mock runs unchanged. Tested with the priced mock in `gaps/budget.config.toml` | No network needed | — |
| 17 | Wake-created agents (`src/runtime/agent_lifecycle.rs:157`) | Leave / cover | A wake after terminal shutdown is **rejected**, and a wake-created agent shares the run's cost tracker | Otherwise a terminated system can spawn an agent outside the budget through a wake | Deterministic HTTP endpoints stay available |
| 18 | Detached children (`src/runtime/executor.rs:1818`, `instance_registry.rs:142`) | Await warden handles only / propagate | A detached child's terminal error (budget, retry limit) is **propagated to the run** and remaining descendants are cancelled; the registry keeps the result instead of `()` | Today `let _ = child_process.run().await` discards it, so the run can still exit 0 | — |
| 19 | Storage identity (`src/runtime/agent.rs:339`) | Stable per-instance keys / restrict | State is keyed by declaration name, as under `forge send` today. With storage enabled, **a second live instance of the same declaration with stored state is rejected before any write**, with an error naming the declaration | Two aliases or spawned children would otherwise resume and overwrite each other's state | Approved by the language owner, 2026-12-20; per-instance keys need a separate decision |
| 20 | Small charges (`src/llm/cost_tracker.rs:41`) | Keep integer microdollars / keep fractions | The tracker **accumulates sub-microdollar charges** instead of truncating each call | Repeated tiny charges would otherwise never exhaust a budget | — |
| 21 | Pool `fastest` losers (`src/runtime/pool.rs:158`) | Abort and document / drain and account | When a budget is configured, losing calls are **not aborted: they finish in the background and their usage is recorded**; the winner returns as before. Without a budget, behaviour is unchanged | An aborted call is still charged by a provider and would never reach the tracker, so repeated races could spend without limit | Costs the losers' full output when a budget is set. Approved by the language owner, 2026-12-20 |

## Changes

| Change | Issue | Contract | Owns | Depends on | Risk |
|---|---|---|---|---|---|
| A | #577 | Decisions 2–4 | `src/checker/command_gate_checker.rs`, alignment in `src/checker/uncertain_checker.rs`, their unit tests, `tests/command_acceptance_tests.rs` | — | high |
| B | #578 | Decision 12 | `src/runtime/state_machine.rs`, `tests/state_machine_tests.rs` | — | low |
| C | #579 | Decisions 5–8, 17 | `src/runtime/{warden,warded,system,executor,agent,agent_lifecycle}.rs` for the retry-limit outcome, its cleanup and the rejected wake; warden tests; new `tests/adoption_retry_tests.rs` | — | high |
| D | #601 | Decisions 9–11, 19 | `src/{main,build}.rs`, `src/runtime/{executor,system,agent,storage}.rs` for storage forwarding and checkpoints; new `tests/adoption_resume_tests.rs` | B, C | high |
| E | #602 | Decisions 13–18, 20, 21 | `src/config.rs`, `src/llm/cost_tracker.rs`, provider fallback, `src/runtime/{executor,skill_executor,pool,agent,agent_lifecycle,instance_registry,warded,system}.rs`, `src/{main,build}.rs`; new `tests/adoption_budget_tests.rs` | C, D | high |
| F | new | Proof and derived surfaces: every closed gap's fixture asserts the fixed behaviour (equal or stronger), closed gaps move to supported rows, retry-cap runs in both passes, the example harness honours mock pricing and an expected runtime error | `tests/fixtures/engineering_team/**`, `scripts/proof-engineering-team.sh`, `examples/validation.toml`, `tests/example_validation_tests.rs`, `docs/forge-reference.md`, `docs/proofs/574-engineering-team.md`, skill/card text, `CHANGELOG.md`, `roadmap.md` | A–E | low |

Order: A, B and C in parallel; then D; then E; then F. A shared file changes owner only after the
previous change is integrated. Changes A–E do not edit the proof fixtures; where a change makes the
proof command fail on a gap fixture that now behaves correctly, that is expected until F and is
stated in the change PR.

## Acceptance

- **Gate.** The three bypasses fail with `E150` through `forge check` and a blocked `forge run`;
  checked equivalents pass. Covered: alias before the gate, reassignment, template confidence,
  several origins, branch joins. `gate-branch` still passes.
- **Retry.** Exit 1 with no watchdog; exactly one terminal escalation; no probe; no restart after
  the threshold; another waiting agent does not keep the run alive; `serve` keeps answering and a
  wake after the trip is rejected.
- **Resume.** Separate processes sharing a fresh root keep memory and a terminal lifecycle state; a
  repeated closeout is rejected; `run` and `send` interoperate; manifest runs, a supervised
  restart, retirement, root isolation, a failing store and two instances of one declaration
  (rejected) are covered.
- **Budget.** The priced mock crosses the limit, the crossing call is recorded, no later sequential
  call is dispatched, exit 1. Covered: no warden, a recoverable warden policy, pool concurrency,
  skills, embeddings, `try/or`, environment precedence, zero and invalid limits; a detached child
  that crosses the budget beside an idle sibling; repeated sub-microdollar charges that exhaust
  the budget; a delayed priced provider losing a `fastest` race; a wake after exhaustion. Trace
  and summary totals still reconcile.
- **Whole.** `cargo test`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `bash scripts/check-forge-examples.sh`, `bash scripts/proof-engineering-team.sh` (no fewer checks
  than today's 96). One real-model run each for retry exhaustion, resume and budget exhaustion,
  each with at least one model call.

## Principles checklist

I a failed check, an exhausted retry and an exhausted budget are never reported as success ·
III budget enforced on the existing tracker; zero cost on non-LLM paths unchanged ·
IV opt-in storage keeps existing runs deterministic · V cleanup precedes every terminal result ·
VIII the terminal escalation, the budget stop and storage failures are traced ·
IX #577 is checker-only; runtime changes add no checker rule.

## Strongest reason this plan fails

It can close all four reproducers and still overstate what an unattended run guarantees: the
budget is a post-call stop, not a ceiling, and resume restores stored state, not timers or
unfinished event handling. If adoption needs a strict ceiling or crash-exact continuation, this
plan is insufficient and that scope must be decided separately.

## Scope change, 2026-12-20

Review showed that stopping every running agent when the retry cap trips needs a single owner for agent tasks, which the runtime does not have. #579 delivers the terminal cap with best-effort stopping; complete cancellation is #613 (approved by the language owner).

Review of #601 showed the same shape: resume under `forge run` holds, while catching a storage error on every wake, correlation and signal-race path is a wider change. #601 delivers resume with checks at system start and at handler checkpoints; the remaining paths are #615 (approved by the language owner).

For #602 the shared budget covers LLM calls FORGE makes itself. Sessions (limited by their own per-session budget) and provider health-check pings are outside it and are #617 (approved by the language owner).

Decision 21 revised (language owner, 2026-12-21): with a budget configured, a pool call waits for all of its workers, bounded by the pool's timeout, instead of letting losers finish in the background. Review showed the background form could lose a loser's cost or budget error when the run ended first.
