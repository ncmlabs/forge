# s1_lifecycle — one terminal outcome from `states` + `requires`?

**Question.** Can `states` + `requires` guards alone give **one terminal outcome** for an objective
(`reviewing -> verified -> completed`) when a `driver` emits from one `on start`: `RevisionProposed(A1)`,
`RevisionProposed(A2)` (supersedes A1), `Approved(A1)` twice (stale), `Approved(A2)`, `Closeout` twice?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s1_lifecycle.forge
FORGE_MOCK=1 FORGE_TRACE=1 FORGE_LOG_LEVEL=quiet timeout 20 ./target/debug/forge run spikes/574/s1_lifecycle.forge 2>&1 >/dev/null | grep -E 'blocked_by_requires|AgentShutdown|"handler":"Finish"'
```

**Observed output.** Best case (6 of 10 runs in the sample below). stdout:
```
proposed A1 current=A1
proposed A2 current=A2
approved A2 lifecycle=reviewing
closeout A revision=A2 completions=1
final completions=1 revision=A2
```
`exit=124` — `timeout` killed it: the process never terminates (see *Guarantee owner*).
`FORGE_TRACE=1` for that run (stdout trimmed, `ts_ms` volatile):
```
{"agent":"driver","event":"AgentShutdown","reason":"channel_closed",...}
{"agent":"coordinator",...,"event":"HandlerCompleted","handler":"Approved","status":"blocked_by_requires",...}
{"agent":"coordinator",...,"event":"HandlerCompleted","handler":"Approved","status":"blocked_by_requires",...}
{"agent":"coordinator",...,"event":"HandlerCompleted","handler":"Closeout","status":"blocked_by_requires",...}
{"agent":"coordinator","event":"HandlerStarted","handler":"Finish",...}
{"agent":"coordinator",...,"event":"HandlerCompleted","handler":"Finish","status":"error",...}
```
Rejected events are **not silent**: each one is traced as `blocked_by_requires` with the handler name,
and no `say` line is produced for it (the body never runs). Note there is no `AgentShutdown` line for
`coordinator` — the driver has one, the coordinator is stuck. A rejection *can* say its own line through
the fail policy — `requires ... on fail: give note("<why>")` with a `pure note` that says — but that
costs 6 of the 50 lines, so it lives in `s1_rejection_say.md` instead.

Ten consecutive runs of the same program (final stdout line):
```
run | intended sequence | final line
 1  | NO  | final completions=0 revision=A2
 2  | yes | final completions=1 revision=A2
 3  | NO  | final completions=0 revision=
 4  | yes | final completions=1 revision=A2
 5  | NO  | final completions=0 revision=A2
 6  | NO  | final completions=0 revision=A2
 7  | yes | final completions=1 revision=A2
 8  | yes | final completions=1 revision=A2
 9  | yes | final completions=1 revision=A2
10  | yes | final completions=1 revision=A2
```
A second 30-run sample: 20 intended / 10 not. Emission order from the single `on start` is
**not** preserved across subscriptions. In one losing run the bus delivered in emit order
(`RevisionProposed, RevisionProposed, Approved, Approved, Approved, Closeout, Closeout, Finish`,
all `"target_agent":"coordinator"`) but the agent dispatched `Approved`-blocked x3 and
`Closeout`-blocked x2 **before** the two `RevisionProposed` handlers: `current_revision` was still
empty, so every approval — including the fresh `A2` — failed `revision == memory.current_revision`.
In another losing run the two `RevisionProposed` handlers ran, then `Finish`, and the coordinator
retired before `Approved` and `Closeout` were ever dispatched (all of them had been delivered).

**Verdict.** `awkward`. The guards are fail-closed and the *safety* half holds — no false
verification, no double completion with a confident reviewer, and rejections are traced. The
*liveness* half does not: the terminal outcome is reached in ~2/3 of runs, and the run never
terminates even when `retire` is called.

**Guarantee owner.**
- Guard evaluation and rejection: **runtime**, `src/runtime/agent.rs:586-604` (failure emits
  `HandlerCompleted status=blocked_by_requires` at `:593-601`, then the `on fail` policy at `:1112-1157`).
- `transition` legality from a guarded handler: **compiler**, `src/checker/states_checker.rs:375-395`
  (E045) and `:357-373` (E044, every transition needs one exact `requires lifecycle ==`).
  A second, matching check runs at runtime in `src/runtime/state_machine.rs:74-90`.
- The *revision* guard (`revision == memory.current_revision`) and the one-completion property:
  **author only**. The compiler sees `requires revision == memory.current_revision` as an ordinary
  boolean expression; nothing checks that a stale revision can never be approved.
- Cross-subscription ordering: **runtime**, `src/runtime/agent.rs:892-909` — one forwarder task per
  `subscribe` clause feeding one shared merge channel, so the interleaving is tokio task scheduling,
  not publish order. Order inside a single event name is preserved (one FIFO channel per subscription);
  order *between* event names is not.
- Non-termination: **runtime**, `src/runtime/agent.rs:980-982` awaits the forwarder tasks after the
  loop breaks, and a forwarder only ends when the bus drops its sender — the bus owns the senders for
  the life of the system (`src/runtime/event_bus.rs:74-90`). So a subscribed agent's `retire` never
  returns. `retire` also reaches the trace as `status":"error"` (`src/runtime/agent.rs:625-636` reached
  from `:928-940`), i.e. an orderly retire is recorded as a failure.

**Principle notes.**
- *VIII Accountability*: guard rejection is compiled-in tracing — good, and the exact handler is named.
  But a graceful `retire` is traced as `status: "error"`, so the trace misreports the cause; and an
  event that was delivered but never dispatched (the second losing run above) leaves no trace at all —
  the causal history of "the closeout never happened" is not reconstructable from the trace alone.
- *IV Composition*: `subscribe` and `retire` do not compose; a subscribing agent cannot leave.
- *V Supervision*: no bounded exit — nothing bounds the hang, and no warden exists to notice it.
- *II Determinism boundary*: here the nondeterminism is on the orchestration side, not the oracle side:
  two runs of a zero-LLM program disagree.

**Probe shape.** The 50-line cap forced one cut: the issue's example starts `open -> reviewing`. The
probe declares only `reviewing -> verified -> completed` (the coordinator starts in the first `from`,
`src/runtime/state_machine.rs:40-46`) and spends those lines on the per-event `say`s and the
`Finish`/`retire` attempt. Adding `open -> reviewing` costs a fourth `states` line plus a 3-line
`on start` handler (`requires` + `transition`), because one `requires` cannot cover two states
(see `s1_illegal_transition.md`).

**Smallest remedy** (not `works`).
1. Order: carry a monotonically increasing publish sequence on the bus payload and merge by sequence
   per agent (or hand the agent one receiver for all of its subscriptions) so one `on start`'s emit
   order is the dispatch order.
2. Exit: after the loop breaks, `abort()` the forwarders instead of awaiting them
   (`src/runtime/agent.rs:980-982`), and record `retire` as its own trace status.
3. Until then, an author who needs ordering must sequence explicitly (e.g. a `step: Number` field plus
   `requires step == memory.expected`), which is application logic, not a runtime guarantee.
