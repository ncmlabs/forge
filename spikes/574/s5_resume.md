# S5 — coordinator resume across processes (spike #574)

Files: `s5_resume.forge` (probe).

## Question

Can a coordinator be stopped and re-established from recorded state in a later process? Does
`memory persistent` survive between processes driven by `forge send`? Is the second closeout
rejected, and by a memory guard or a lifecycle guard? Does a `lifecycle:` state survive too? Does
the same sequence under `forge run` lose everything? Which commands persist memory and lifecycle,
where does that data live, is `forge send` output machine-readable, and what is the smallest change
that would let `forge run` resume a coordinator?

## Command

```sh
export PATH=$HOME/.cargo/bin:$PATH
export FORGE_STORAGE_ROOT=$PWD/.cache/spike574/store
P=spikes/574/s5_resume.forge
rm -rf .cache/spike574 && mkdir -p .cache/spike574
# (a) one OS process per step
for step in 'open O1' 'verify A2' 'closeout' 'closeout' 'report'; do
  FORGE_MOCK=1 timeout 60 ./target/debug/forge send $P $step
done
# (a-extra) reopen, then a duplicate closeout
FORGE_MOCK=1 timeout 60 ./target/debug/forge send $P open "O2"
FORGE_MOCK=1 timeout 60 ./target/debug/forge send $P closeout
FORGE_MOCK=1 timeout 60 ./target/debug/forge send $P report
# (a-json) machine-readable form
FORGE_MOCK=1 timeout 60 ./target/debug/forge send --json $P report
# (b) the whole sequence inside a system, twice (expected to lose everything)
FORGE_MOCK=1 timeout 60 ./target/debug/forge run $P
FORGE_MOCK=1 timeout 60 ./target/debug/forge run $P
```

## Observed output

(a), one process per step:

```
--- send open O1
OPENED|O1|lifecycle=waiting
--- send verify A2
VERIFIED|A2|lifecycle=open
--- send closeout
CLOSED|completions=1|lifecycle=open
--- send closeout
NOT_OPEN|waiting
--- send report
REPORT|objective=O1|verified=A2|completions=1|lifecycle=waiting
```

Memory survives between processes: `verify` in a fresh process sees `objective=O1` set by the
previous process, and `closeout` sees `verified=A2`. The printed `lifecycle` is the value bound at
dispatch time, i.e. **before** the handler's own `transition`, which is why `open` and `closeout`
print the pre-transition state (`src/runtime/agent.rs:564-583`).

The second closeout is rejected, but not for the reason it looks like. `closeout` ended in the
terminal state `closed`; in the next process the coordinator is back in `waiting`, so the
`requires lifecycle == open` guard fires. The state was written to disk and then silently discarded
on restore — see "Guarantee owner". (a-extra) shows the consequence:

```
--- send open O2 (reopen after the failed restore)
OPENED|O2|lifecycle=waiting
--- send closeout (duplicate completion)
ALREADY_COMPLETED|1
--- send report
REPORT|objective=O2|verified=A2|completions=1|lifecycle=open
```

A second objective (`O2`) is accepted because the coordinator was rewound to `waiting`, so
`objective` is overwritten. The **memory** guard does hold: the duplicate closeout returns
`ALREADY_COMPLETED|1` and `completions` stays at 1.

JSON form:

```
{"status":"success","command":"send","data":{"agent":"coordinator","event":"report",
 "file":"spikes/574/s5_resume.forge","output":[],
 "result":"REPORT|objective=O2|verified=A2|completions=1|lifecycle=open"},
 "context":"dispatched report to coordinator","next_steps":[],"warnings":[],"cost":0.0,
 "error":null,"duration_ms":93}
```

`forge send --json` is machine-readable: the handler's `give` value is `data.result`
(`src/main.rs:3638-3652`); `data.output` is the `say` buffer (empty here — none of the dispatched
handlers `say`).

(b), two `forge run` invocations of the system, byte-identical output:

```
system 'co': starting
system 'co': spawned 1 agent(s), 0 warden(s)
RUN_RESTORED|objective=|verified=|completions=0|lifecycle=waiting
RUN_WROTE|objective=O1|verified=A2|completions=1|lifecycle=waiting
system 'co': all agents exited
0 LLM calls · 0 tok · $0.000 · 0.3s
```

(`forge check` reports `[W041] Warning: terminal state 'closed' in 'Coord' has no outgoing
transitions` — exit 2, warnings only — and `forge run` re-prints it on stderr; trimmed above.)

Run 1 wrote `O1 / A2 / 1`; run 2 reads `RUN_RESTORED` as empty, `0`, `waiting` again — nothing
survives. Both runs exit cleanly (no subscriptions in this probe). `forge run` never touches the
storage root: `md5sum .cache/spike574/store/store.redb` was `ddc0fc1d…` before and after an extra
`forge run`, and the only file under the root is `store.redb` written by the `forge send` steps.

(c) `correlate on <Event>.<field>` with `mode: wake` under `forge send`: **not exercised.**
`send_to_agent` builds one `AgentProcess` and calls `dispatch` (`src/main.rs:3586-3631`); it never
calls `with_event_bus` (`src/runtime/agent.rs:799-849`) and never constructs a system runtime, so
there is no bus and no WakeService to drive a correlation under `send`. `mode: wake` is driven by
`WakeService`, spawned only from `SystemRuntime::start` (`src/runtime/system.rs:564-576`, `:653-712`),
which itself refuses to start without storage (`:674-676`).

## Verdict

`awkward`.

- `memory persistent` really does survive separate OS processes under `forge send`, and a duplicate
  completion is rejected by the memory guard. Award that half.
- A **terminal** lifecycle state does not survive: closing an objective silently rewinds the
  coordinator to the initial state on the next process, which then accepts a second objective and
  overwrites the first. That breaks the worked-example step 3 ("re-establish the coordinator from
  recorded state … the report should still show one objective") and the adoption rule's
  "duplicate completion" concern.
- `forge run` cannot resume anything: memory and lifecycle are lost between runs, and the command
  does not open storage at all.

## Guarantee owner

- **`forge send` persistence — runtime, unconditional.** `send_to_agent` always opens storage
  ("even non-persistent agents need memory to survive across forge-send invocations",
  `src/main.rs:3571-3573`) via `open_forge_storage` (`src/main.rs:1549-1559`), which resolves
  `<root>/store.redb` (`src/runtime/storage.rs:152`, root precedence `:154-181`). Memory is written
  after every dispatch under `agent:{name}:memory` (`src/runtime/agent.rs:692-734`) and the
  lifecycle under `agent:{name}:lifecycle` (`:735-739`); both are read back at construction
  (`:323-328`, `:332-337`). The compiler guarantees nothing here: the names are string keys and a
  handler that `retire`s the agent skips the write entirely (the write sits after the `RetireSignal`
  early return, `:625-636`).
- **The terminal-state restore bug — runtime, and it is a real defect.**
  `StateMachine::set_current` only accepts a saved state that exists as a `from` key in the
  transition graph (`src/runtime/state_machine.rs:67-71`), and the graph is built from `from` keys
  only (`:44-53`). A terminal state such as `closed` is a `to` only, so `set_current("closed")`
  is a silent no-op and `current` stays at the initial state (`:34-40`). The write side is correct —
  `src/runtime/agent.rs:736-739` stores `closed`; the read side drops it. This also explains why `open "O2"`
  succeeded: the coordinator was `waiting`, not `closed`.
- **Non-terminal states do survive — observed.** `verify "A2"` in a fresh process saw
  `lifecycle=open`, which the previous process had transitioned into.
- **`forge run` persistence — runtime, and it is simply absent.** `TaskExecutor::run`'s system
  branch constructs the runtime with the five-argument `SystemRuntime::new`
  (`src/runtime/executor.rs:1094-1104`), which leaves `storage: None`
  (`src/runtime/system.rs:77-85`, `:234`), so `AgentProcess::new` receives `None`
  (`src/runtime/system.rs:495-504`) and neither restores (`src/runtime/agent.rs:323`, `:332`) nor
  writes memory. `forge run` also never opens the storage root: the only `ForgeStorage` opens in
  `src/main.rs` are `store recover` (`:1365`), `send` (`:1552`) and `serve` (`:2903`, `:2919`), and
  the only `executor.with_storage` call is inside `serve_program` (`:2912`). Confirmed by the
  unchanged `store.redb` checksum.
- **Which command persists what.** `forge send` — always, to `<root>/store.redb`. `forge agent`
  (REPL) — only when the agent declares `memory persistent` (`src/main.rs:3251-3254`). `forge serve`
  — opens `<root>/server.redb` for the server executor (`src/main.rs:2903-2907`) and wires it into
  the system runtime (`:2991-2993`), a different file from `send`'s, so the two commands do not
  share coordinator state. `forge run` — nothing.
- **Read-not-observed.** `correlate`/`schedule` wake paths need storage and the WakeService
  (`src/runtime/system.rs:674-676`), so under `forge run` they are skipped; adding a `correlate`
  block would also make the agent subscribe, which per S4 prevents the run from exiting. Not
  exercised here.

## Principle notes

- **Principle I (Honesty).** The runtime reports `CLOSED` for a closeout that it then forgets. The
  next process answers `NOT_OPEN|waiting` — a confident, wrong story about its own state, with no
  warning that a restore was refused. `set_current` silently ignoring an unrepresentable state is
  exactly the "silent fallback" the principle forbids.
- **Principle VIII (Accountability).** The resumption decision is traceable only by replaying
  processes. `forge send` emits no trace frame for the memory/lifecycle restore, and nothing
  records that `closed` was written and then dropped.
- **Principle V (Supervision).** A supervisor cannot re-establish a coordinator from recorded
  state: after closeout the recovered coordinator is in the wrong lifecycle state, and under
  `forge run` there is no state to recover from at all.
- **Principle IV (Composition Completeness).** The same agent behaves differently depending on
  which command drives it — memory persists under `send`, vanishes under `run`. A primitive whose
  guarantees depend on the entry point is not composable.

## Smallest remedy

1. **Fix the restore (blocking, one function).** In `StateMachine::set_current`
   (`src/runtime/state_machine.rs:67-71`), accept any state present as a `from` **or** a `to` in the
   graph (build a name set at construction), and surface a failed restore instead of ignoring it.
   Nothing else needs to change: `agent.rs:737` already writes the correct value.
2. **Make `forge run` resume (small).** Two wirings, no new API: open the storage root in the `run`
   path the way `send` does (`src/main.rs:1549-1559`, reusing `store.redb` so the two commands
   share one coordinator), and pass it into the system runtime in `TaskExecutor::run`
   (`src/runtime/executor.rs:1094-1104`) using the existing `SystemRuntime::with_shared_storage`
   (`src/runtime/system.rs:379-388`), which is already called from `serve_program`
   (`src/main.rs:2991-2993`).
3. **Guard the substitution (small).** `open` should be rejected when `completions > 0` for the
   objective, not only when the lifecycle says `waiting`, so a bad restore cannot silently start a
   second objective.
