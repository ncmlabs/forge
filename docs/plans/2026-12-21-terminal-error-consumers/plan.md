# Plan: terminal errors from descendants and wake-created agents (#623, #624)

## Goal

A budget or retry-limit error from a detached descendant under `fn main`, or from an agent created
by a wake in a system, fails the run before it reports success.

## Decisions

| # | Point | Decision | Reason |
|---|---|---|---|
| 1 | Where a `fn main` run gets an instance registry | `TaskExecutor::run`, `fn main` branch: use the supplied registry or create one. No CLI call-site edits, no new builder | every entry point converges on `run()` |
| 2 | When detached results are read | While the `fn main` body runs and after it finishes | an inline parent can stay alive after its child failed; reading only afterwards would never return |
| 3 | Wait before success | `forge run` waits for every detached descendant, with or without a budget. A descendant that never ends keeps the run alive | same rule a `system` follows (#546); a retry-limit error must not depend on a budget setting |
| 4 | On a terminal error | Abort the tracked descendants, await the aborted handles outside the registry lock, return the error. An error from the body itself wins | reuse `abort_detached` |
| 5 | Spawn-to-registry handoff | No suspension point between `tokio::spawn` and `track_detached`: take the registry write lock first, then spawn and track | a cancelled parent awaiting the lock would drop the handle and orphan the child |
| 6 | Wake-created agents (#624) | `AgentLifecycle` hands the handle to the registry's detached list; the `spawned` map is deleted. The system monitor is the only consumer | no second drain loop |
| 7 | Identity after completion | The spawned task returns the original `run()` result after dropping the process and unregistering its own instance id, on success and on error | otherwise the already-live fast path returns a finished instance |
| 8 | Wake after a terminal failure | On a budget or retry-limit error the task terminates the lifecycle before unregistering, so a later wake is rejected | reuse the existing terminal predicate |
| 9 | End of the system monitor | On normal completion the monitor closes detached tracking under the same registry write lock as its final "nothing running" check. A handle tracked after that is not retained and not aborted (it runs unobserved, as before this change); a handle tracked before it is consumed by the monitor | closes the window where a wake admitted at exit was aborted with its result unread, and bounds retained handles under `forge serve` |
| 10 | Wakes after the monitor has ended under `forge serve` | Out of scope: such an agent's terminal error has no consumer. Documented; follow-up issue | the existing later-wake test keeps passing |
| 11 | Pool workers and the registry | Out of scope; follow-up issue | #623 is about spawn chains |
| 12 | The 250 ms output grace in `main.rs` | Unchanged | separate cleanup |

## Changes (non-overlapping files)

- **#623** owns `src/runtime/executor.rs`, `tests/adoption_fn_main_terminal_tests.rs`,
  `tests/fixtures/adoption/fn_main/`.
- **#624** owns `src/runtime/agent_lifecycle.rs`, `src/runtime/instance_registry.rs`,
  `src/runtime/system.rs`, `tests/adoption_wake_terminal_tests.rs`, `tests/fixtures/adoption/wake/`.

## Acceptance

#623: (a) a delayed grandchild crosses the budget after its parent and `fn main` finished: typed
error, exit 1, one JSON error envelope, earlier output and the charge kept; (b) a child fails while
its inline parent is still alive: error within the test deadline; (c) successful descendants finish
before success, with and without a budget; (d) a detached retry-limit error fails the run without a
budget; ordinary and storage errors unchanged; (e) single-file and manifest paths.

#624: (a) an agent retires, is re-created by a wake and crosses the budget beside an idle sibling:
`SystemRuntime::start()` returns the typed error; (b) successful wake-created work keeps the system
alive until it completes; (c) an ordinary failure removes the old id and the next wake creates a new
one; (d) a terminal failure rejects the next wake; (e) a wake racing the last agent's exit is either
consumed by the monitor or left running, never aborted with its result unread; (f) the existing
later-wake test is unchanged.

## Principles

I no false success. III accounting unchanged. V cleanup on completion. VII spawned agents tracked.
VIII existing traces kept. IX no checker change.
