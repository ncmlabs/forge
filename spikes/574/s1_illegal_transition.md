# s1_illegal_transition — what does the lifecycle checker actually refuse?

**Question.** What are the exact `forge check` diagnostics for (a) `transition to completed` from a
state with no such edge, (b) a `transition to` with no lifecycle guard, and (c) a transition behind a
guard the checker calls opaque?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s1_illegal_transition.forge
```

**Observed output.** Verbatim, errors and warnings trimmed to their headline + help (`exit=1`):
```
[E045] Error: illegal transition from `reviewing` to `completed`
 10 │     transition to completed
   │ Help: add this transition to the states block, or fix the state name
[E044] Error: unguarded transition to `reviewing` in handler `ForceOpen`
 15 │     transition to reviewing
   │ Help: add `requires lifecycle == CurrentState` to guard this transition
[W040] Warning: lifecycle guard in handler `AnyMove` is too complex for static analysis
 20 │     requires lifecycle != open on fail: give "opaque"
   │ Help: use `requires lifecycle == StateName` for precise analysis
[W041] Warning: terminal state `completed` in `ObjectivePhase` has no outgoing transitions
```
The third agent (`opaque_move`, `requires lifecycle != open` + `transition to completed`) produces
**only W040** — no `E045`. The compiler stops checking transition legality as soon as the guard is
not the exact shape `lifecycle == State`.

**Verdict.** `works` for (a) and (b); the checker is honest about (c) but the guarantee is
shape-dependent, which is a documented `awkward` corner rather than a silent hole.

**Guarantee owner.**
- `E045` illegal edge and `E044` unguarded transition: **compiler**, `src/checker/states_checker.rs:357-373`
  (E044) and `:375-395` (E045). The from-state is taken from the handler's exact lifecycle guard
  (`:328-336`); an opaque guard yields `guarded_state = None` and the legality loop is skipped (`:396`),
  with `W040` emitted at `:301-315`.
- A second, matching check runs at runtime on the actual current state:
  **runtime**, `src/runtime/state_machine.rs:74-90` (`transition()` returns
  `IllegalTransition` when no edge matches).
- The initial state is the first `from` of the first edge: **runtime**,
  `src/runtime/state_machine.rs:40-46`.

**Principle notes.**
- *VIII Accountability*: the warning names the handler and the exact span, and points at the fix.
- *IX Boundary*: the checker is conservative in the right direction — an opaque guard is flagged as
  unverifiable rather than assumed legal. What is missing is a checked way to express "this handler may
  run in either of two states and the transition is legal from both": `requires lifecycle == open or
  lifecycle == reviewing` degrades to opaque and *trades away* the E045 guarantee, and two exact guards
  are `E041` conflicting guards. A handler that must accept the same event in two lifecycle states
  (e.g. a superseding `RevisionProposed` while `open` and while `reviewing`) therefore cannot carry a
  statically checked transition at all.

**Smallest remedy.** Accept a disjunction of exact guards as a checked guard
(`requires lifecycle == open or lifecycle == reviewing`) and check legality against every listed state,
instead of degrading it to `W040`/opaque.
