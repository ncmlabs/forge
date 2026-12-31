---
plan: 835-transition-guards
issue: 835
tier: M
protocol_version: 1
base: 0600988
slices: 1
---
# Evaluate the conditions of state transitions

## Contract
1. **Names.** A condition sees `memory` and nothing else of the agent: no parameters, locals, `lifecycle` or state names. Literals, pure functions and pure built-ins work as elsewhere. A bare name is a check error; if a bound agent has a memory field of that name, the hint is `memory.<name>`. `memory` appears only as `memory.<field>`: `memory["x"]`, `(memory).x` and `memory` alone are errors, so that every field is checked. A name with a capital letter is an error unless it is a variant declared in the program; today such a name passes and counts as true.
2. **Time.** Evaluated by `transition to X`, on the memory at that moment: earlier writes of the handler count, later ones do not.
3. **Edges.** Only edges from the current state to X, in the order written. The first that has no condition or whose condition is true permits the transition. An error or an unsure value ends the search. Self-transitions are ordinary edges.
4. **False.** If every matching edge is false: runtime error like an illegal transition, naming both states and the position of each false condition. The state is unchanged, the rest of the handler does not run, earlier memory writes stay, also persistent ones. If another task changed the state during the evaluation, that is a runtime error too, never a silent success. A warden treats it like every handler error.
5. **Truth.** Same truth test as `if` and `requires`. A value that is not `sure` is an error, whether true or false. Errors inside the condition are passed on unchanged.
6. **Check.** Errors for: a name other than those in 1; `memory.<field>` that a bound agent does not declare (each binding checked, the agent named; also after merging files); an operation the pure rules forbid (model calls, effects, `try`), any use of `skill` or of a pool; a function from a boundary that the file may not use. A block bound to no agent gets all checks except the field check.
7. No model call, no cost, no change to `lifecycle` as the handler sees it (`tests/fixtures/engineering_team/recovery/resume.forge` relies on the value from its start).

## Decisions
| Point | claude | codex | agy | Decision and reason |
|---|---|---|---|---|
| Keep or remove `when` | keep | keep | keep, removal is a strong alternative | Keep. `requires` runs before the writes of a handler and only for that handler; the condition states a rule for all handlers at the moment of the change. `room_agent` is the example: 1 becomes 2 inside `on join`. The reference already promises it |
| Names | `memory`, `lifecycle` | `memory` | `memory` | `memory` only. `lifecycle` is always the state on the left of the arrow |
| False | error | error | error | Error. A silent skip lets the handler go on as if the state had changed |
| Unsure | as `requires` | error | error | Error: memory fields keep their confidence, and a state change is not to rest on a guess |
| Not a Bool | as `requires` | error | as `if` | As `if` and `requires`: one truth rule in the language |
| Forbidden operations | as `requires` (warning) | error | error | Error: no working program can depend on a condition that never ran |
| Unconditional edge beside a conditional one | - | - | new warning | Not built; rule 3 defines it |
| `lifecycle` after a transition | - | update | unchanged | Unchanged, see 7 |
| Trace event for transitions | - | yes | yes | Missing for all transitions, not only conditional ones: #838. The failed handler is traced today |
| Slices | 1 | 3 | 4 | 1 PR: between slices, check and run would disagree |

Not built: automatic transitions, rollback of memory, a failure policy for transitions, bare field names, static proofs.

## Slice 1 (Risk: high, because of the lock around agent memory)
Owns: `src/runtime/state_machine.rs`, `Stmt::TransitionTo` in `src/runtime/executor.rs`, `src/checker/{resolution_checker,states_checker,pure_checker,boundary_checker}.rs`, `src/diagnostic_codes.rs`, the conditioned programs in `tests/fixtures/`, tests, `docs/forge-reference.md`, `CHANGELOG.md` (`Changed`).

- `TransitionEdge.condition` holds the expression. Copy the matching edges and the memory record under the lock, release it, evaluate, lock again, change the state only if it is still the one evaluated for. No path changes the state past a condition: `StateMachine::transition` refuses conditional edges or is replaced.
- Programs: `room_agent` → `memory.player_count == 2`; both sensei files → `memory.last_assessment_score`, `memory.absorbed_count`, after showing that each handler writes the field before it transitions, else correct the handler; `batch_assess` in `sensei.forge` tries `novice -> expert`, an edge that does not exist: follow the split version; wiki → its five names exist nowhere and its handlers state the preconditions: remove the conditions, also on the content page. No dummy fields, no `when true`. Examples in the reference use `memory.` and show an agent.

Acceptance: `when 1 > 2` stops the transition and the handler, state unchanged; `1 < 2` passes; write before the transition visible; parameters and locals rejected by check; unknown field rejected, with two agents of which one has it, and with merged files; two edges to one target, in both orders; self-transition; unsure value; division by zero in the condition; pure function in it; model call rejected; warden sees a failed handler; after a refusal and a restart the stored lifecycle is the old one and earlier memory writes are there; a capitalized name and each other form of `memory` rejected; a function of a forbidden boundary rejected; state changed by another task during the evaluation; the corrected programs check, and each handler with a transition runs with a mock. Messages speak of the condition, not of a "pure function".
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo run -- check --manifest tests/fixtures/sensei/forge.project.toml`, `cargo run -- check --merge tests/fixtures/wiki/shared.forge tests/fixtures/wiki/server.forge`.

## Strongest reason this fails
A program for which "not yet" is normal must ask with `if` before the transition, so the condition is written twice, and a forgotten `if` that was harmless becomes a failed handler after memory was already written.
