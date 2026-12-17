# S3 — warden recovery: can an interrupted worker be recovered with a bounded number of retries?

## Question

After the warden restarts a crashed `implementer`, how does the `coordinator` re-dispatch `attempt: 2`, and can any FORGE agent observe the warden's action itself? Variant 2: what is the terminal observable state when the worker always crashes (does the coordinator learn about the `Escalate`)? Does a restart wipe worker memory, so the coordinator has to own the attempt counter?

## Command

```bash
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
# variant 1 — crashes on attempt 1, recovers on attempt 2 (default)
timeout 60 env FORGE_MOCK=1 FORGE_TRACE=1 ./target/debug/forge run spikes/574/s3_recovery.forge
# variant 2 — worker always crashes
timeout 60 env FORGE_MOCK=1 FORGE_TRACE=1 S3_MODE=always ./target/debug/forge run spikes/574/s3_recovery.forge
# the minimal reproducer for the terminal state of both runs
timeout 60 env FORGE_MOCK=1 FORGE_TRACE=1 ./target/debug/forge run spikes/574/s3_retire_hang.forge
```

`S3_MODE=always` only flips the crash predicate on line 30 (`env.get("S3_MODE", "once") != "always"`); the file is otherwise identical, so both variants are one checked-in probe.

## Observed output

Variant 1, stdout (exit code `124` — killed by `timeout`: the run cannot exit once a subscribed agent retires, see the reproducer below):

```text
coord: dispatched A attempt 1
coord: worker ready -> re-dispatched A attempt 2
impl: finished A attempt 2; boot count 1
coord: A completed at attempt 2
```

Variant 1, `FORGE_TRACE=1`, the lines that answer the question (trimmed):

```json
{"agent":"implementer","event":"AgentStarted","pid":6,"ts_ms":25}
{"event":"Msg","source_agent":"implementer","subscribers":1,"ts_ms":27}      <- first "ready": coordinator not up yet, lost
{"agent":"coordinator","event":"AgentStarted","pid":6,"ts_ms":31}
{"agent":"implementer","event":"ward_action","failure_type":"Crash","response":"Restart","retry_count":1,"scope":"This","ts_ms":35,"warden":"boss"}
{"agent":"implementer","event":"AgentStarted","pid":6,"ts_ms":40}            <- restart: fresh instance
{"event":"Msg","target_agent":"coordinator","ts_ms":41}                      <- restart's "ready" reaches the coordinator
{"event":"say","text":"impl: finished A attempt 2; boot count 1","ts_ms":43} <- boot counter is 1 again, memory was wiped
{"event":"say","text":"coord: A completed at attempt 2","ts_ms":46}
```

Variant 2 (`S3_MODE=always`), stdout (exit code `124`):

```text
coord: dispatched A attempt 1
coord: worker ready -> re-dispatched A attempt 2
```

Variant 2, stderr (verbatim, trimmed to the end of the run — nothing follows):

```json
{"agent":"implementer","event":"ward_action","failure_type":"Crash","response":"Restart","retry_count":1,"scope":"This","ts_ms":23,"warden":"boss"}
{"agent":"implementer","event":"ward_action","failure_type":"Crash","response":"Escalate","retry_count":2,"scope":"This","ts_ms":35,"warden":"boss"}
[warden] ESCALATED: warden 'boss' escalated agent 'implementer' (failure: Crash, retries: 2). Agent removed from supervision.
{"active_agents":[],"degraded_agents":["implementer"],"event":"supervision_tree","ts_ms":35,"warden":"boss"}
```

Reproducer `s3_retire_hang.forge` (a subscriber that receives one event and retires), stdout + exit code:

```text
listener got 1
EXIT: 124
```

with the trace ending at the retire, and no `AgentShutdown` for `listener`:

```json
{"agent":"listener","event":"HandlerStarted","handler":"Ping","ts_ms":11}
{"event":"say","text":"listener got 1","ts_ms":12}
{"agent":"listener","confidence":null,"duration_ms":1,"event":"HandlerCompleted","handler":"Ping","status":"error","ts_ms":13}
```

## Verdict

`awkward`.

Recovery itself works and is bounded: the warden restarts the worker, the restart is traced (`ward_action` … `"response":"Restart","retry_count":1`), and the escalated variant produces `Escalate` at `retry_count: 2` plus a `supervision_tree` snapshot with `degraded_agents:["implementer"]` — the terminal retry bound is the ladder's last rung, enforced by the runtime. What is *not* runtime-provided:

1. **The coordinator learns about the restart only by accident of scheduling.** The only observable "worker is back" signal is the restarted agent's `on start` emitting `ready`. The *first* `ready` is lost (the warded worker is spawned before the unsupervised coordinator — `subscribers:1` above is the worker's own subscription), and the design only works because the restart happens after the coordinator is up. There is no subscription for "agent restarted".
2. **A FORGE agent cannot observe the warden's action.** `ward_action`, `supervision_tree` and the escalation are tracer/stderr only; nothing is published on the event bus, so no `subscribe` can see them.
3. **The coordinator's counter is application state, and the run cannot end.** The attempt counter must live in the coordinator because a restart really does wipe worker memory (observed: `boot count 1` after the restart of an instance that had already booted once). Emitting the final `done` and then `retire` *silently drops the event*, so the worker needs the `timer drain: 1s` detour, and even then the system never exits (exit `124`) once any subscribed agent has retired.

## Guarantee owner

- Retry bound / ladder selection: **runtime** — `src/runtime/warden.rs:144-154` (`effective_response` walks `after` clauses on the cumulative count from `RetryTracker::record`, `src/runtime/warden.rs:48-54`), traced at `src/runtime/warden.rs:210-220`.
- Restart action and scope: **runtime** — `src/runtime/warded.rs:620-633` (nudge/restart/replace/downgrade are all "restart" in v1).
- Escalation → `degraded_agents` + `supervision_tree`: **runtime** — `src/runtime/warded.rs:634-648`.
- Memory wipe on restart: **runtime** — `spawn_one` builds a fresh `AgentProcess` (`src/runtime/warded.rs:327-342`); nothing carries memory over. Confirmed by the observed `boot count 1`.
- Coordinator re-dispatch on the restart's `ready`: **only how this program was written** — no compiler or runtime guarantee; it depends on spawn order (`system.rs` spawns warded runtimes before unsupervised agents, then unsupervised agents in `use` order).
- "No agent can subscribe to a warden action": **runtime** — `ward_action` goes to the `Tracer` only (`src/runtime/warden.rs:210-220`); `execute_action` never touches `self.event_bus` (`src/runtime/warded.rs:619-655`); no `publish` call exists for it anywhere in `src/runtime/`.
- Emit-then-retire drops the event: **runtime** — the `RetireSignal` arm `break`s before `drain_event_sink` (`src/runtime/agent.rs:930-933` vs the successful path at `src/runtime/agent.rs:941`; the same shortcut exists for `on start` at `:873-879` and for timers at `:954-957`). `executor.rs:1909` is where self-`retire` raises it.
- A retired subscriber keeps the run alive: **runtime** — the shutdown path awaits the per-subscription forwarder tasks (`src/runtime/agent.rs:896-906` spawn them, `:979-982` awaits them), and the bus never drops a subscriber's `Sender` (no `unsubscribe` exists; `src/runtime/event_bus.rs:74-90` is the only registration path). So `rx.recv()` never returns `None` and the agent task never finishes; `AgentShutdown` is never traced.
- Startup delivery (`on start` emit vs subscriber): **runtime ordering**, matching issue #545 — warded agents are spawned first (`src/runtime/system.rs:540-549`).

## Principle notes

- **V (Supervision)** — the ladder is real and the app writes the happy path, but the supervisor's most important decision (give up) is invisible to the supervised system: there is no event an application can subscribe to, so "let the supervisor handle the rest" ends in a process an operator must kill. The probe also shows the escalated worker is *removed*, not replaced, and nothing tells the coordinator to stop re-dispatching.
- **VIII (Accountability)** — good: every decision is traced (`ward_action` carries warden, agent, failure type, response, scope, retry count; `supervision_tree` carries the degraded set). Gap: the trace is not consumable *by a FORGE program*, so an application cannot close the loop without reading stderr; and `retry_count` is a cumulative per-(agent, failure-type) counter, not an attempt id.
- **VII (Human ceiling)** — the escalation reaches a human only through stderr text; `escalate to human` in an agent is metadata in the event sink, not a delivered message.
- **I (Honesty)** — the app-side counter is correct; the runtime never claims a retry bound it does not enforce. But the hard cap in variant 2 is "2 lifetime crashes of this type", not "2 per window", which the syntax (`after 2:`) does not say.
- **IX (Boundary)** — the retry policy is declarative and checked by the compiler (all six failure types required), yet the *recovery protocol* (who re-dispatches what after a restart) is entirely application code with no primitive.

## Smallest remedy

1. **Publish the warden's decision on the bus.** In `execute_action` (`src/runtime/warded.rs:620`) publish one event — `WardenAction { warden, agent, failure_type, response, scope, retry_count }` (+ `degraded`) — through the existing `self.event_bus`. Then `subscribe WardenAction where agent == memory.self` is a normal, compiler-checked way for the coordinator to learn about a restart or an escalation, and it removes the need for the `on start`-emits-`ready` trick (and its #545 ordering hazard).
2. **Drain the event sink before the `RetireSignal` break** (`src/runtime/agent.rs:930-933`, and the `on start`/timer shortcuts): three lines moved, and `emit`-then-`retire` stops losing events.
3. **Unsubscribe on agent exit** (or drop the bus-side `Sender` when the agent task ends) so the shutdown await at `src/runtime/agent.rs:979-982` can complete: a system whose subscribed agents retire must be able to exit `0`.
4. Application-side, until (1) exists: keep the attempt counter in the coordinator (as here), treat "no `ready` within N seconds" as a give-up timer, and never rely on a `ready` from `on start` for startup (bind the subscriber first, per #545).
