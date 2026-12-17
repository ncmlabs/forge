# S3 — `max_retries`: is the retry bound enforced, and what is the terminal observable state?

## Question

With `max_retries 2 per 10s then escalate` on a worker that always crashes, does the runtime enforce a bound and reach a terminal state? Suspicion to confirm or refute: the circuit breaker's half-open recovery (`src/runtime/warded.rs` ~526-596) re-probes forever with no terminal event.

## Command

```bash
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 env FORGE_MOCK=1 FORGE_TRACE=1 ./target/debug/forge run spikes/574/s3_max_retries.forge
echo "exit: $?"
```

## Observed output

Exit code `124` (killed by `timeout`; the run is still re-probing when the 60s cap fires).

stdout — the app-level chain keeps feeding a worker that cannot survive (trimmed):

```text
impl: up
coord: dispatched A attempt 1
impl: up
coord: worker ready -> re-dispatched A attempt 2
impl: up
coord: worker ready -> re-dispatched A attempt 3
... attempts 4, 5, 6 (one per probe cycle)
```

stderr — the ladder runs, the breaker trips, and then nothing terminal ever happens (trimmed; the `half-open` / `died during recovery` pair repeats at ts ≈ 5042, 20054, 35068, 50081 until the kill):

```json
{"agent":"implementer","event":"ward_action","failure_type":"Crash","response":"Restart","retry_count":1,"scope":"This","ts_ms":19,"warden":"boss"}
{"agent":"implementer","event":"ward_action","failure_type":"Crash","response":"Restart","retry_count":2,"scope":"This","ts_ms":29,"warden":"boss"}
[warden] CIRCUIT BREAKER: warden 'boss' tripped — stopping all agents. Deterministic endpoints continue serving.
{"active_agents":[],"degraded_agents":["implementer"],"event":"supervision_tree","ts_ms":33,"warden":"boss"}
[warden] boss: half-open recovery — sleeping 5s before probe
{"agent":"implementer","event":"AgentStarted","pid":5,"ts_ms":5042}
[warden] boss: probe agent 'implementer' died during recovery, retrying
[warden] boss: half-open recovery — sleeping 5s before probe
{"agent":"implementer","event":"AgentStarted","pid":5,"ts_ms":20054}
[warden] boss: probe agent 'implementer' died during recovery, retrying
...
```

No `"response":"Escalate"` `ward_action`, no final `supervision_tree`, no process exit: the declared `then escalate` never happens.

## Verdict

`impossible`.

The bound that is *actually* enforced is the escalation ladder's last rung (here `on crash: restart, self` with `after 2: escalate` — bounded at 2 lifetime crashes per agent+failure-type), **or** the group circuit breaker, which does not terminate anything: on trip it stops every managed agent and then re-probes forever. The suspicion is confirmed. `max_retries … then escalate` is worse than unimplemented: the escalation word is parsed and thrown away, and each half-open cycle calls `reset_all()` on the retry tracker, so the breaker can never even re-trip on the same failure pattern. The terminal observable state is "degraded, still probing, evidence only on stderr" — a supervising operator must kill the process.

## Guarantee owner

- Circuit-breaker trip condition: **runtime** — `src/runtime/warden.rs:226-234` compares the group failure count in the window against `max_retries.count`; the window log is `src/runtime/warden.rs:39,65-70`.
- Trip → stop all + degraded + `supervision_tree`, then the unbounded half-open loop: **runtime** — `src/runtime/warded.rs:480-503`.
- Cooldown (half the window, clamped to 5-120s) and the probe-with-no-terminal-outcome: **runtime** — `src/runtime/warded.rs:514-522` and `:526-596` (`Ok(true)` = "keep retrying" has no counter, no cap, and on the retry path the probe's death is not routed through `handle_signal`, so it is not even counted).
- `reset_all()` per cycle: **runtime** — `src/runtime/warded.rs:535`, `src/runtime/warden.rs:84-87`.
- `then escalate` is discarded: **compiler** — the grammar requires the phrase (`grammar/forge.pest:458-460`) but the AST has no field for it (`src/ast.rs:462-465`) and the parser reads only count and window (`src/parser.rs:2722-2732`); no runtime code reads any terminal clause.
- Ladder escalation (the bound that *does* hold) and `Escalate` → `degraded_agents`: **runtime** — `src/runtime/warden.rs:144-154`, `src/runtime/warded.rs:634-648`.

## Principle notes

- **I (Honesty)** — the syntax promises a terminal escalation the runtime does not perform. A program that writes `then escalate` is telling its operator something false; the trace never contradicts it, it simply stops.
- **V (Supervision)** — "let the supervisor handle the rest" fails at the one point where the supervisor cannot recover: after the breaker trips there is no terminal rung, so recovery degrades into an infinite, invisible retry loop (the Daemon warning in the principle text: resilient but unable to degrade gracefully *to a stop*).
- **VIII (Accountability)** — the trip is traceable (`supervision_tree` with `degraded_agents`), but "the system is now in an endless probe loop" is only inferable from repeated stderr lines; nothing in the machine-readable output distinguishes "degraded and recovering" from "degraded forever".
- **VII (Human ceiling)** — the human is never told; the probe keeps spending work (each cycle respawns an agent that immediately crashes, and the coordinator keeps re-dispatching).

## Smallest remedy

1. Make the half-open loop bounded and terminal: in `src/runtime/warded.rs:496-502`, count consecutive failed probes and, at the limit, stop probing, keep `degraded_agents`, trace a final `supervision_tree`, and return `Ok(())` so the run exits with a worded reason instead of hanging.
2. Honor the declared terminal word: keep `escalate` in `MaxRetries` (`src/ast.rs:462`, `src/parser.rs:2722`), trace one `ward_action { response: "Escalate", retry_count }` when the cap is reached, and publish it on the event bus (see `s3_recovery.md`, remedy 1) so the coordinator can stop instead of re-dispatching forever.
3. Until then: an application must own the bound — a coordinator-side attempt cap with a give-up timer — and must never rely on `max_retries … then escalate` for a terminal state.
