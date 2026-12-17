# S6 — can FORGE itself reconstruct "what happened to objective O1" from events?

## Question

Can a FORGE agent (`auditor`) rebuild an objective's history — objective, attempts per package, verified revision per package, completions, duplicates — from events alone, without a transcript? How many lines does that cost, what is awkward about it, and is the output reproducible? And what does the runtime give *without* the auditor (per run, per agent/role, per attempt; observed, estimated or unavailable)?

## Command

```bash
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
# with the auditor (reconstructs the closeout); the run cannot exit afterwards — see Verdict
timeout 60 env FORGE_MOCK=1 FORGE_TRACE=1 ./target/debug/forge run spikes/574/s6_auditor.forge
# the same scripted history with no auditor and no subscriber: terminates, so the run summary exists
timeout 60 env FORGE_MOCK=1 ./target/debug/forge run --json spikes/574/s6_control.forge
# static plan (estimated cost per operation)
./target/debug/forge cost spikes/574/s6_auditor.forge
# determinism: 10 unloaded runs
for i in $(seq 1 10); do timeout 5 env FORGE_MOCK=1 ./target/debug/forge run spikes/574/s6_auditor.forge 2>/dev/null | grep closeout; done | sort | uniq -c
# ordering reproducer: 6 parallel workers x 8 runs, count the dispatch orders
mkdir -p spikes/574/.order
for w in 1 2 3 4 5 6; do ( for i in $(seq 1 8); do timeout 2 env FORGE_MOCK=1 ./target/debug/forge run spikes/574/s6_event_order.forge > spikes/574/.order/$w-$i.txt 2>/dev/null; done ) & done; wait
for f in spikes/574/.order/*.txt; do tr '\n' ' ' < "$f"; echo; done | sort | uniq -c
```

`attempt` is carried in the history payload but the auditor counts `started` events per package instead of trusting the number; the driver emits the history from parallel arrays so that adding an event costs no extra line inside the 50-line probe budget.

## Observed output

Good run — the common case (14 of 14 unloaded runs, with and without `FORGE_TRACE=1`; stdout follows, then the run hangs and `timeout` kills it with exit `124`, see Verdict):

```text
worker: mock response
closeout O1: A 2 tries, B 1 tries, verified A=A2 B=B1 , completions 2, duplicates 1
```

Same command, one of the runs in a parallel-load batch (`FORGE_TRACE=1`; every `History` event was published and delivered to the auditor, and the auditor still reported nothing):

```text
worker: mock response
closeout O1: A 0 tries, B 0 tries, verified , completions 0, duplicates -1
```

```json
{"event":"History","source_agent":"driver","subscribers":1,"ts_ms":12}   <- x10, delivered
{"event":"Report","source_agent":"driver","subscribers":1,"ts_ms":19}
{"agent":"auditor","event":"HandlerStarted","handler":"Report","ts_ms":19}   <- no History dispatch at all
{"event":"say","text":"closeout O1: A 0 tries, B 0 tries, verified , completions 0, duplicates -1","ts_ms":20}
```

The traces that answer the cost/confidence question, from the same run (`llm_response`, 2 calls, neither attributed to an agent):

```json
{"confidence":0.8500000238418579,"cost_usd":0.0,"event":"llm_response","model":"mock-model","operation":"reason","provider":"mock","tokens_in":4,"tokens_out":3,"ts_ms":19}
{"confidence":0.8500000238418579,"cost_usd":0.0,"event":"llm_response","model":"mock-model","operation":"reason","provider":"mock","tokens_in":4,"tokens_out":3,"ts_ms":28}
```

Without the auditor (`s6_control.forge`), stdout + the envelope's summary (exit `0`):

```text
worker: mock response
{"status":"success","command":"run", ... "summary":{"confidence":{"min":0.85,"p50":0.85},"cost_usd":0.0,"duration_ms":345,"llm_calls":2,"tokens_in":0,"tokens_out":0,"warden_events":0} ... }
```

`forge cost spikes/574/s6_auditor.forge` (the only per-role attribution that exists):

```text
Operation    Location                        Tokens In Tokens Out  Est. Cost
reason       agent driver.on start                  10       1000     0.0150
reason       agent worker.on start                  10       1000     0.0150
Total                                               20       2000     0.0301
```

## Verdict

`works` — with an important caveat: the auditor reconstructs the closeout **from events only** in 20 lines of FORGE, and the record is correct (`A 2 tries, B 1 tries, verified A=A2 B=B1 , completions 2, duplicates 1`), but the runtime gives the auditor **no event-order guarantee**, so the same program printed an empty closeout in 5 of 48 runs under load.

### The auditor's size, and what was awkward

The auditor is **20 lines** (`spikes/574/s6_auditor.forge:26-45`) inside a 50-line probe; the whole probe is driver (history) + 1 worker + auditor.

- **No maps / no string keys.** Per-package counters need one memory field and one `if` per package (`a_tries`, `b_tries`, and separate branches). "Verified revision per package" degenerated into a stringly-typed accumulator — `memory.revs = memory.revs + "{package}={revision} "` — because nothing can be keyed by a runtime string; the closeout therefore prints `verified A=A2 B=B1 ` with a trailing space. With a map/record keyed by `package` the auditor would be about 8 lines.
- **No `subscribe` wildcard or multi-event form.** "Subscribe to all of them" costs one declaration and one handler name per event type. The probe folds the five history event types into one `History` event with a `kind` discriminator (the named kinds `started`/`failed`/`proposed`/`verified`/`completed` are payload values) — five separate event declarations alone would have cost 20 lines of the 50-line budget.
- **No emitters in the payload.** A handler only sees the payload fields, positional args and an `event` record of those same fields (`src/runtime/agent.rs:916-925`); `EventPayload.source_agent` exists (`src/runtime/event_bus.rs:20-25`) but is never bound, so the auditor cannot tell *who* emitted an event unless the emitter writes it into the payload. Attempt attribution therefore had to be carried as data.
- **No durable closeout.** The auditor's memory is process-local (no store on the `run` path), so the record exists only as a `say` line — which for system agents leaks to stdout even in `--json` mode (see below), i.e. it is not machine-readable.
- **The auditor cannot retire cleanly** (see `spikes/574/s3_retire_hang.forge` and `s3_recovery.md`): `retire` in the same handler invocation as an `emit` drops that event, and a retired subscriber keeps the run alive, so the process must be killed.

### Determinism

- 10 unloaded runs: **10/10 identical** (`10 closeout O1: A 2 tries, B 1 tries, verified A=A2 B=B1 , completions 2, duplicates 1`).
- 48 runs under parallel load: **5 produced `A 0 tries … duplicates -1`**, with no `event_delivery_failed` trace and every `History` delivered. Cause: each `subscribe` gets its own receiver and its own forwarder task into one merge channel (`src/runtime/agent.rs:894-906`), so the *merge order across subscriptions is scheduling-dependent*; when `Report` (published last) is enqueued first, the auditor's `retire` on `Report` ends the run before the 10 `History` events queued behind it are dispatched.
- Minimal confirmation in `spikes/574/s6_event_order.forge` (2 events, 2 subscriptions, one emitter, 48 runs under the same load): **20 of 48 runs dispatched the second-published event first** (`second 2 first 1`; an earlier batch with a scratch copy of the same probe gave 28/48). Within one subscription order is preserved; across subscriptions it is not.

### What the runtime gives without the auditor

| Signal | Per run | Per agent / role | Per attempt | Nature |
|---|---|---|---|---|
| LLM calls | `data.summary.llm_calls` = 2 (tracer counters, children and pool workers included) | **unavailable** in `run`: neither `llm_response` carries `agent`, even though `worker` declares `memory persistent` | unavailable — no attempt id exists in any event or summary | observed |
| Tokens | **present but under-reported**: `summary.tokens_in/out` = `0` while the same run's `llm_response` lines report `tokens_in 4 / tokens_out 3` per call | unavailable | unavailable | observed (wrong) |
| Cost | `summary.cost_usd` = `0.0` (mock; a real provider would be lost for the same reason as tokens); envelope `cost` = `0.0` | unavailable per agent; `forge cost` attributes *by declaration site* (`agent driver.on start`), the closest thing to a role | unavailable | observed (run) / estimated (plan) |
| Confidence | `summary.confidence {p50, min}` = 0.85/0.85 | unavailable per agent; `llm_response.confidence` per call | unavailable | observed |
| Elapsed time | `summary.duration_ms` = 345, envelope `duration_ms` | partially: `HandlerCompleted.duration_ms` per handler invocation (not an agent total) | unavailable | observed |
| Warden actions | `summary.warden_events` = 0 here (and it counts real interventions in `s3_recovery.forge`: 1) | `ward_action` names warden + agent + failure type + response + scope + retry count — per action | unavailable: `retry_count` is a cumulative per-(agent, failure-type) counter, not an attempt id | observed |

Two further `--json` breaks on the auditor run itself: the envelope is **never emitted** (the process is killed while the retired subscriber hangs), and the raw `say` lines are printed to stdout ahead of it, so stdout is not one JSON document even in JSON mode (the `#550` family; `data.output` also stays `[]`).

## Guarantee owner

- The closeout itself: **only how this program was written** — no compiler or runtime guarantee that an objective's history is complete, ordered or attributable.
- Event delivery is traced and *lossy by design*: `EventBus::publish` uses `try_send` and drops on a full channel with a trace (`src/runtime/event_bus.rs:105-140`, capacity 64) — **runtime**.
- Cross-subscription ordering: **runtime** — one forwarder task per subscription into a shared merge channel (`src/runtime/agent.rs:894-906`), drained by a `tokio::select!` loop (`src/runtime/agent.rs:911-968`). Nothing stamps or preserves publication order across subscriptions.
- `llm_response.agent` requires `memory persistent` **and** wired storage: **runtime** — `src/runtime/agent.rs:441-446` calls `with_persistent_memory`, the only setter of `agent_name` (`src/runtime/executor.rs:546-555`), and the tracer only adds `agent` when it is `Some` (`src/tracer.rs:204-220`). `forge run` builds the system runtime without storage (`src/runtime/executor.rs:1096-1103`); storage is wired only on the server path (`src/main.rs:2902-2930`, `:2992`).
- `tokens_in/out`, `cost_usd` in the summary come from the `CostTracker` (`src/cli_output.rs:218-233`), which is propagated to spawned children and pools (`src/runtime/executor.rs:1797,1821,2629,2862`; `src/runtime/pool.rs:208,229`) but **never to system agents** — `SystemRuntime`/`WardedRuntime` have no cost tracker field at all (no `cost` reference in `src/runtime/system.rs` or `src/runtime/warded.rs`). Hence `llm_calls` counts system agents (tracer) while their tokens/cost are silently `0`.
- `--json` system-run behaviour (`say` on stdout, no envelope on a hanging run): **runtime** — `with_stdout_echo(!out.json)` is set only on the run's own executor (`src/main.rs:2252`); an agent's executor defaults to echo on (`src/runtime/executor.rs:265`), the flag is forwarded to spawned children and pool workers (`src/runtime/executor.rs:1796,1820`; `src/runtime/pool.rs:207,228`) but never to a system agent (`AgentProcess::with_stdout_echo`, `src/runtime/agent.rs:477`, has no caller in `system.rs`/`warded.rs`). The envelope itself is written only after `executor.run()` returns (`src/main.rs:2296-2300`), so a run that never returns emits no JSON at all.

## Principle notes

- **I (Honesty)** — worst finding of the probe: the summary reports `llm_calls: 2` next to `tokens_in: 0, tokens_out: 0, cost_usd: 0.0` for calls whose own trace lines show 4/3 tokens. A cost dashboard built on `--json` would silently under-count every system run, and an empty auditor closeout is indistinguishable from a clean objective.
- **VIII (Accountability)** — the events exist and are traced (good), but they are not *sufficient*: no source agent in the payload, no ordering across subscriptions, no attempt id, no durable record. "External systems can consume FORGE traces" is true of stderr, not of the program itself.
- **III (Token economy)** — attribution by role is exactly what the economy principle needs (which role spent the tokens) and is unavailable in `forge run`; only the static plan (`forge cost`) names a location.
- **IX (Boundary)** — the auditor *is* the deterministic, cheap side of the boundary (zero LLM calls for reporting, as #574 asks) and it works; its input, however, is the non-deterministic side (event delivery), and no runtime guarantee covers that boundary.
- **VII (Human ceiling)** — a closeout that can silently read `0 tries / duplicates -1` is worse than no closeout: it looks like a measurement.

## Smallest remedy

1. **Stamp every published event with a monotonic sequence number** in `EventBus::publish` and dispatch the merge channel in sequence order (or give each agent a single bus channel instead of one per subscription). This is the root cause of the flaky closeout and of the `second 2 first 1` reordering; without it no FORGE program can reconstruct a history from events.
2. **Expose `source_agent` to handlers and `where` filters** (bind it next to `payload.fields` at `src/runtime/agent.rs:916-925`), so an auditor can attribute an event to a role without asking every emitter to duplicate it.
3. **Propagate the run's `CostTracker` into `SystemRuntime`/`WardedRuntime`** (the `with_cost_tracker_opt` plumbing already exists for children and pools) so `summary.tokens_in/out` and `cost_usd` stop being `0` for agent calls.
4. **Bind a durable knowledge store on the `run` path** (or let the auditor `learn` into one) so the closeout is a record, not a `say`; and fix the `--json` system-run contract (agent `say` belongs in `data.output`, and a hanging run should still emit its envelope).
5. Application-side today: subscribe with a single event type per agent (ordering is only guaranteed within one subscription), treat the auditor as best-effort and cross-check `duplicates` against an independent counter, and read cost from the plan plus the trace, never from `summary.tokens_*` for system runs.
