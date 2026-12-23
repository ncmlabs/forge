---
tier: L
protocol_version: 1
plan: run-ownership-613-631
objective: forge-c1550
base: a3fec69
slices: 6
issues: [613, 631, 590]
---

# Plan: one owner for running agent work (#613, #631, #590)

## Goal

After a `system` or `fn main` run stops on a terminal error, nothing it started is still running,
registered or subscribed, and a late wake publishes nothing (#613). Agents spawned from a pool
worker's handler are tracked by the run like any other spawn chain (#631). Agent resources are
cleaned up on every exit, including abort (#590).

## Non-goals

- No grammar, AST, checker or configuration change.
- #632: what a system that finished *normally* does with later wakes under `forge serve`.
  Today's behaviour and its test stay.
- #595: the half-open probe it describes no longer exists (`warded.rs` and `warden.rs` have no
  probe code since #579). Close as superseded once slice 5 lands; no test for removed code.
- External sessions (`session_manager.rs`), #615, #617.
- Process trees: only the direct child of a command is killed, on every platform. Shell children
  are #643. Documented ceiling.
- No `tokio-util`, no cooperative cancellation protocol, no new parameter on CLI entry points.

## Decisions

| # | Point | claude | codex | agy | Decision | Evidence |
|---|---|---|---|---|---|---|
| 1 | Tier | M | L | L | **L** | 6 slices, 12 runtime files, process signals, one contract decision (3) |
| 2 | Where ownership lives | the registry itself, no new type | a run owner beside the registry | round 1: a `TaskGroup` inside the registry; round 2: a per-run owner | **A per-run `RunOwner`** (new `task_owner.rs`, std + tokio only) holds admission state, owned instance ids and tracked tasks. `InstanceRegistry` stays a lookup table. `SystemRuntime::start` and `TaskExecutor::run` create the owner; no CLI entry-point change | round 2, both supports: a registry can be supplied and shared (`executor.rs:1295`, `system.rs:389`, `warded.rs:172`), so a registry-wide `Stopped` would stop a second run. My round-1 position was wrong |
| 3 | Stop deadline | one deadline | wait for confirmed completion, possibly forever | one deadline, report `false` | **One overall deadline. A task that has not ended is reported as outstanding and never counted as stopped; admission stays sealed.** | this is the DoD of #613; a task inside a synchronous call cannot be aborted (`warded.rs:877` tests this). codex dissent kept: the literal goal is not guaranteed for such a task |
| 4 | Admission states | closed flag | normal closure distinct from terminal | `Open / ClosedNormal / Stopped` | **Two states, `Open / Stopped`.** `Stopped` rejects every spawn, registration and wake. Normal completion does not touch the owner: detached closure stays with the registry, which keeps #624 decision 9 | `abort_detached` reuses the normal-completion flag today (`instance_registry.rs:241`), so a parent mid-poll can still spawn. Landing this as a third owner state bought nothing and put a second source of truth beside `close_detached`; the registry flag already covers the normal path |
| 5 | Instance id before subscription | not seen | in | in | Every spawn path sets the instance id before `with_event_bus` | only `warded.rs:396` calls `with_instance_id`; on the other paths `unsubscribe_instance` matches nothing |
| 6 | Admission order | hold the registry guard across spawn | acquire locks before registering | round 1: subscribe first; round 2: registry then bus | Take the registry write guard, reject if stopped, then the bus write guard, then subscribe + register + spawn + track with no suspension point. Same order as `warded.rs:390` today. Applies to detached, inline, wake, unsupervised and warded spawns | round 2, both supports: a creator cancelled between subscribing and admission leaves a subscription no owner knows about. Cancelling while waiting for either guard now leaves nothing |
| 7 | Late-wake publication | lifecycle check only | gate at the publish itself | gate schedule, webhook and correlation paths | All three publishers check the owner's stopped flag **while holding the bus guard**; `stop` sets the flag, then passes the bus write lock. `AgentLifecycle::is_terminated` reads the same flag. A refused webhook returns 503 and traces no `webhook_received` | `executor.rs:783` traces a rehydrate failure and still publishes; a check before the bus await still lets a publish through after stop |
| 8 | Subprocesses | `kill_on_drop` | kill and wait, process group | `kill_on_drop` + process group on unix | `kill_on_drop(true)` and a process-group kill on unix for foreground `command`, `exec`, skill subprocesses and background commands. **Stop waits, inside the one deadline, for the process and the command manager's reader and watcher tasks to end**; what has not ended is reported as outstanding | round 2, both supports: a signal is a request, not an exit; `command_manager.rs:126-148` starts three tasks nobody awaits **Revised during slice 2, reviewed by both supports:** process-group kill is deferred to #643. `forge run` has no interrupt handler, so a child in its own process group would survive Ctrl-C, which it does not today (both supports confirmed; an `isatty` shortcut is unsafe). Slice 2 kills and awaits the direct child only; cleanup never waits for pipe end-of-file, and output readers are aborted, so a surviving shell child cannot stall the stop. agy: approve. codex: object to closing #613 on the narrowed acceptance, because a shell's backgrounded child survives while the owner reports zero. **Resolution: #613 stays open until #643 lands**, unless the owner narrows it |
| 9 | #590 | part 1 (cleanup) | in | in, including the shutdown trace | **In, both parts** | #613 cannot hold without it; the trace is in the same `Drop` |
| 10 | #632 | out | out | out | Out | unanimous |
| 11 | #595 | fold in if cheap | out, separate | out, obsolete | Out; close as superseded | no probe code remains |
| 12 | Normal completion | — | — | must not seal the run | The normal exit at `system.rs:811` only drains the wake service. Only error and partial-startup paths call `stop` | today it calls `stop_system_work`, harmless only because the flag is shared; with three states it would reject later wakes and break #624 decision 9 |
| 13 | Blocking cleanup | sync `Drop` guard | keep it off the supervisor | — | Timers and command signals are cancelled in `Drop`; worktree removal runs as a blocking task the owner tracks, after the agent's commands have ended. The worktree is guarded from creation (`executor.rs:1980`), not from `with_worktree_branch` | a stalled `git worktree remove` (`sandbox.rs:79`) inside `Drop` would block the monitor so it could not return at the deadline |
| 14 | `AgentShutdown` on abort | in `Drop` | — | needs an armed flag | Traced from `Drop` only when the agent was armed at the spawn commit point and has not traced its own shutdown | pool workers, `forge send`, the REPL and built binaries call `dispatch()` and never `run()`; an unconditional trace would be false for them |
| 15 | Work arriving after stop | refuse the spawn | — | also refuse the fallback | A pool call refused by the owner returns the refusal and does not run its fallback; a flow wave with a refused stage aborts and awaits the stages already started | `is_terminal` in `pool.rs:23` matches budget errors only, so the fallback would run commands and LLM calls after the stop |
| 16 | System teardown | one sequence, one deadline | one sequence | three races | Partial-startup teardown runs while the start gate is still held closed; the wake service's catch-up listens for shutdown and its join is bounded with an abort; under a `SystemRuntime` a warden's terminal path seals the owner, aborts and returns at once, leaving the single bounded wait to the system | a dropped gate reads as open (`agent.rs:1080`); catch-up sleeps 5 s per schedule deaf to shutdown; a warden's own 2 s wait keeps the run unsealed and doubles the deadline |

## Slices (disjoint files)

Order: 1, then 2, then 4, then 3 and 5 in parallel, then 6. (Revised: the pool and system
slices need the executor to carry the owner, which slice 4 adds. The two `PoolExecutor::new` call
sites in `executor.rs` therefore move from slice 4 to slice 3.) Integration branch
`feature/613-run-ownership`.

| # | Risk | Depends | Owns | Contract |
|---|---|---|---|---|
| 1 Run owner | high | — | `src/runtime/task_owner.rs` (new), `src/runtime/mod.rs`, `src/runtime/instance_registry.rs` | `RunOwner`: admission states `Open / Stopped`, owned instance ids, tracked tasks (async and blocking) with a drop guard that removes its own entry, `stop(registry, bus, deadline) -> outstanding`. Stop order: set flag, abort, unregister and unsubscribe owned ids, wait, prune. Two owners on one registry do not affect each other. Registry: register-with-id; `unregister` forgets the owned id. Existing detached API keeps working until callers migrate. Slice 6 records the outcome: two states, no blocking `try_spawn` (blocking cleanup has its own `spawn_cleanup_blocking`), and normal detached closure stays with the registry (#655) |
| 2 Resource cleanup (#590), run as two parts with disjoint files: A subprocesses and timers, B agent | high | 1 | A: `src/runtime/command_manager.rs`, `src/runtime/timer_engine.rs`, `src/runtime/skill_executor.rs`. B: `src/runtime/agent.rs`, `tests/agent_cleanup_tests.rs` | Decisions 8, 13, 14. `CommandManager` takes the `Command` (not a spawned child), tracks its tasks under the owner and has `Drop`. Timers keep an abort handle and use a biased select. A synchronous subscribe variant for decision 6. Cleanup order: timers, commands, worktree |
| 3 Pool wiring (#631) | low | 1, 2, 4 | `src/runtime/pool.rs`, and the two `PoolExecutor::new` call sites in `src/runtime/executor.rs` | Task workers, agent workers and the fallback executor receive the run's registry and owner; decision 15. Winner, timeout, fallback and budget behaviour otherwise unchanged. A pool worker does not subscribe itself to the bus |
| 4 Executor | high | 1, 2 | `src/runtime/executor.rs`, `tests/adoption_fn_main_terminal_tests.rs` | `run` creates the owner and shuts down its own command manager on a terminal stop. Detached **and inline** spawns follow decisions 5 and 6; an inline instance stays registered on normal exit. Flow stages in a `JoinSet` under the owner, wave order kept, decision 15. `command` and `exec` through the slice-2 helper. Correlation emit follows decision 7, including a stop after a successful rehydrate. Worktree guard from creation |
| 5 System and wardens | high | 1, 2, 4 | `src/runtime/system.rs`, `src/runtime/warded.rs` | `start` creates the owner. Unsupervised agents, warded runtimes and managed agents follow decisions 5 and 6. Decisions 12 and 16. A cancelled join during stop is not a crash and traces no `ward_action`. Restarts and the `after N` ladder do not seal the run. A warded runtime never stops the owner it runs under |
| 6 Wakes and acceptance | high | 1, 2, 4, 5 | `src/runtime/agent_lifecycle.rs`, `src/runtime/wake_service.rs`, `src/runtime/http_server.rs`, `tests/adoption_owner_stop_tests.rs` (new), `docs/forge-reference.md`, `CHANGELOG.md` | Wake creation follows decisions 5 and 6; decision 7 on schedule (both modes) and webhook (both modes) paths; catch-up part of decision 16; the cleanup guard starts no task once the owner is stopped. Cross-slice acceptance suite below, kept in the existing adoption suites: the planned `tests/fixtures/adoption/owner/` path was never needed (#655). The reference documents the direct-child limit on unix and Windows and recommends argv-form `command` where termination matters. #613 stays open on #643 |

One existing assertion changes: `tests/adoption_fn_main_terminal_tests.rs` (near line 1053) expects
the leaf to stay registered after a terminal stop. That was the leak. It becomes "not registered
after stop"; the mid-run check stays. No other test is edited.

## Acceptance

Tests use barriers, channels, FIFO end-of-file and paused tokio time. No sleeps. MockProvider only.

1. Budget and retry-limit errors from unsupervised, warded, detached, wake-created and
   pool-descendant agents stop the run: zero owned instances registered, zero owned subscriptions.
2. A parent held inside its current poll tries to spawn after the stop began: no child starts,
   registers or subscribes. A creator cancelled while waiting for admission leaves no subscription.
3. A wake held after rehydration and before publication resumes after the stop: zero publications,
   on schedule, webhook (both modes) and correlation paths, observed by a subscriber the run does
   not own. The webhook answers 503.
4. An instance and a bus subscriber not owned by the run survive the stop and keep working. With two
   owners on one registry, stopping one leaves the other able to run and spawn.
5. Foreground and background `command` processes (the direct child) have exited before
   `run()` / `start()` returns (unix).
6. Pool workers (task, agent, fallback) that spawn detached chains: success waits for them, a
   child's terminal error fails the run, an outer terminal error stops the child.
7. Early `retire`, handler error, abort before first poll and abort mid-handler each cancel
   timers and background commands, remove an owned worktree and trace one `AgentShutdown`.
8. A task inside a synchronous call at stop, and an inline agent whose worktree removal is held:
   `stop` returns at the deadline and reports one outstanding task each time.
10. A pool call and a flow wave that arrive after the stop run no worker, stage or fallback.
11. A startup that fails on its second agent leaves the first one stopped with no handler run.
9. Unchanged: normal completion, restarts, `after N`, a wake after normal completion, typed error
   precedence, output and cost accounting.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib runtime::
cargo test --test adoption_owner_stop_tests -- --test-threads=8
cargo test
bash scripts/proof-engineering-team.sh
```

Real-world validation in `forge-verify` against Bercastle: a system whose detached agent runs
`command ["sleep", "60"]` (argv form, so `sleep` is the direct child) beside an agent that crosses
the budget. Expect exit 1 and no `sleep` left.

## Principles

V: one teardown covers agents, children, pool workers, flow stages, timers, subprocesses and
worktrees. VII: every spawn path, pool workers included, is tracked. VIII: one `AgentShutdown` per
aborted agent; no false crash trace. III and IV: no accounting or purity change. IX: runtime only.

## Objection pass (round 2)

Both supports returned blockers with concrete failure scenarios; I confirmed each against the code
at a3fec69 and accepted all of them. They changed decisions 2, 6, 7 and 8 and added 12 to 16.
Nothing was rejected, so no blocker is open. Known limit recorded at the slice 2 audit: a skill subprocess is killed when its task is aborted,
but the run does not wait for its exit. Accepted notes: unbiased timer select, the cleanup
guard's fallback spawn, bounded owner memory under `forge serve`, and the invalid multi-filter
`cargo test` command. Accepted limit from #655: a spawn the stopped run refused still traces
`AgentShutdown("aborted")` for a process that never ran. Suppressing it by checking whether `run()`
was entered trades that narrow false trace for a missing one, because the stop's seal also aborts an
admitted agent before its first poll — the case decision 14 requires to stay traced. The refused
trace is left as is.

## Strongest reason this fails

Abort cannot interrupt a synchronous call (file I/O, a `redb` transaction, `git worktree`), so
"nothing is running" holds only at the deadline's mercy; decision 3 reports this, it does not
prevent it. The plan also grew from five decisions to sixteen in one review round, which is a
sign that slice 6's acceptance suite, not the slice contracts, is what will find the remaining
gaps. And one missed spawn boundary makes an empty owner false evidence, which is why
acceptance observes real process and task exit, not the owner's count.
