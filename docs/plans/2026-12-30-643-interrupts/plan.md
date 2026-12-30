---
plan: 643-interrupts
issue: 643
tier: L
protocol_version: 1
base: 1b638df
approved: 2026-12-30 by the owner, all slices, with the change to password prompts
slices: 5
---
# Stop cleanly on Ctrl-C / SIGTERM, then kill command process groups

## Contract
1. **First signal** (SIGINT or SIGTERM, ctrl_c on Windows) at every program entry point: in this order: (a) seal the owners, so nothing new starts, (b) drop the run future, a running system stops through its own `stop_system_work` so that wake service and wardens are joined, (c) shut down the command managers, those of agents too, (d) await the owners, (e) end the session processes as at a normal exit (stored state stays resumable). One library function does (a)–(e) for all entry points. Then, one stderr line or one `--json` document (`status: error`, `error.type: interrupted`, output and cost so far), exit 130 or 143.
2. **Second signal** while that runs: all known process groups are killed synchronously, exit at once with the code of the second signal; a JSON document is written only if none was begun.
3. **Servers** (`forge serve`, generated server): a clean stop after the first signal exits 0, as Ctrl-C does today, because it is the normal end of a server; an expired 1 s drain is still a clean stop; only an exceeded 3 s stop limit or a second signal gives 130/143.
4. Handlers exist only at entry points, registered before the first spawn, bind or session resume. The runtime takes a shutdown future, it installs nothing (`shutdown_signal` leaves `http_server.rs`).
5. Unix: every process started for `command`, `exec`, skills and sessions gets its own session and group (`setsid`). It has no controlling terminal: `sudo`/`ssh` that ask on `/dev/tty` fail at once with their own message instead of hanging. The group gets SIGKILL on stop, timeout, cancel. Children start with the default action for SIGINT and SIGTERM, also when FORGE itself was started with them ignored. Windows: direct child only.
6. A command that has **ended by itself, with any exit code,** is let go as today: a detached child (`server >/dev/null 2>&1 &`) survives as today. `command ... background true` is the owned form.

## Decisions
| Point | claude | codex | agy | Decision and reason |
|---|---|---|---|---|
| Group primitive | `process_group(0)` | open: noninteractive or full terminal control | `setsid` | `setsid`: same size, no hang on `/dev/tty`. Terminal hand-over is job control and not built |
| Descendants of a successful command | let go | keep owned until the run ends | let go | Let go. Owning needs an identity after the leader is reaped, which is unsafe (d) or keeps a zombie per command. DoD case (`... & wait`) has a live leader |
| Group id after reaping | kill before reap | never use a bare id | never after reap | Never signal after reaping. Therefore `run_foreground` reads the pipes to the end first and reaps after that; today both run at once, and a grandchild holding the pipe would outlive an already reaped leader |
| Live-leader entry while `wait()` reaps | - | - | reap under the lock through SIGCHLD | The entry is removed directly after `wait()` returns. The window is microseconds and a wrong hit needs the system to hand out the same id again in it; a wrapper around tokio's child is not worth that |
| Proof of group exit | wait for leader | bounded, truthful | sentinel pipe | No sentinel: SIGKILL goes to the whole group before the leader is reaped and cannot be caught; tests poll with a limit. The pipe costs descriptor handling and new failure modes |
| Spawn against second signal | set of live leaders | no child outside the registry | set of live leaders | One process-wide set; spawn and insert happen under its lock (short, not async) |
| How the stop reaches the run | drop future, stop owner | actual owners exposed | new `subscribe_stop` in the owner | Drop the future, then stop the owners that hold the work (#753 shares the owner with a system run). No new subscription unless a test shows that dropping is not enough |
| Server owner | one | separate | separate | Keep system and endpoints separate; an internal system error must not end HTTP. `wire_server` returns the system's owner and handle |
| Serve order | drain 5 s | one deadline, all at once | 1 s drain, 3 s stop | Stop accepting, event streams end at once, drain up to 1 s, then stop endpoints, system, sessions together within the existing 3 s limit |
| Exit code of a server | 0 or 130, open | 130/143 | 130/143 | 0 for a clean stop: today's behavior; service managers read other codes as failure |
| `test --expect` | missed | make cancellable | async and forward | tokio child in a group of its own, so that one Ctrl-C reaches it once; every signal is forwarded, on the second one it gets 1 s to kill its groups before it is killed; `cost: null` in its interrupted document |
| REPL input | open | own thread | own thread with handshake | Own `std::thread` with a channel, no handshake: exit goes through `process::exit` |
| Skill subprocesses without owner | missed | pass owner | pass owner | Pass the owner (both calls), slice 5 |
| Parent gets SIGKILL | nothing | nothing | nothing | Documented limit |

Not built: options or variables for deadlines, SIGHUP/SIGQUIT, terminal hand-over, job objects, `PR_SET_PDEATHSIG`, a grace period before SIGKILL for commands, a turn-cancel in `forge agent`.

## Slices (one after the other; each its own PR to `development`)
0. **Done (#803, #805):** every session manager of the process is in one list and `stop_sessions_for_exit()` stops them all. Prerequisite.
1. **Runtime stop. Risk high.** `task_owner.rs`, `executor.rs`, `system.rs`, `agent.rs`, `session_manager.rs`. The stop function in the order above; `SystemRuntime` takes a shutdown request and runs its existing partial-start and full stop; start gate is not released by a dropped start; opening the default session manager separate from resuming, so an interrupt during resume still sees it; the exit stop of the sessions takes a limit and writes the states inside it. Acceptance without signals: scripted tests for each, background command gone, wake service and wardens joined.
2. **CLI entry points. Risk high.** `cli_signal.rs` (new), `lib.rs`, `cli_output.rs`, `cli_schema.rs`, `schemas/`, `main.rs` except serve, tests. `run` (file, manifest), `trace`, `test`, `test --expect`, `send`, `agent`. `send` and `agent` leave a background command running today at every exit; the common stop ends that.
3. **Servers. Risk high.** `http_server.rs`, `server_wiring.rs`, serve in `main.rs`. Endpoint and webhook work runs under the endpoint owner (503 when stopped), because dropping the server future does not end requests; event streams end on the stop.
4. **Generated programs.** `build.rs`: the three templates use the functions of 1–3; compiled and signalled in one test build.
5. **Process groups. Risk high.** `process_group.rs` (new), `runtime/mod.rs`, `command_manager.rs`, `session_adapter.rs`, `skill_executor.rs` and its call in `executor.rs` (one call with tracer and owner), hook for the second signal, reference, CHANGELOG. Six existing tests (#659, #665) whose writer or pipe holder sits in the killed group get one outside of it, assertions unchanged. Tests run a script without `exec`: where `sh` is dash, `command "sh x.sh"` is two processes and only the first is ended today.
Slices 1 to 4 are useful on their own: a terminal's Ctrl-C still reaches the shell's children, because they share the group.

## Objection pass
All blockers of both models are taken over above, except the reaping wrapper (decision table).

## Strongest reasons this fails
- Dropping the run future leaves work that no owner holds (blocking tasks, detached tasks): the tests with a busy agent and a blocking tool must show it.
- A user relies on a password prompt inside `command`: breaks with slice 5, visible at once, documented.
