# s1_rejection_say — can a guard rejection still `say` a line?

**Question.** `s1_lifecycle.forge` spends its 50 lines without a `say` on the rejected path; a rejected
handler body never runs, and the fail policies are `silent | log | escalate | crash | give <expr>`. Is
there a `give <expr>` that says something, so the coordinator can report one line per accepted **and**
rejected event?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s1_rejection_say.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s1_rejection_say.forge
```
(`timeout` is required: the run has no exit — see `s1_lifecycle.md`.)

**Observed output.**
```
$ forge check spikes/574/s1_rejection_say.forge
[W041] Warning: terminal state `verified` in `ObjectivePhase` has no outgoing transitions
$ FORGE_MOCK=1 forge run spikes/574/s1_rejection_say.forge
rejected: stale
```
`approved A1` is never printed: both guards run before the body, the revision guard fails, the fail
policy calls `note("stale")`, and `note` says its line before returning. `run exit=124` (hang, as in the
main probe).

A `task` helper instead of a `pure` one also compiles but adds a warning:
```
[W075] Warning: requires clause calls task `note` which may be stochastic
  10 │     requires 1 == 2 on fail: give note("stale")
     │                                   ╰─── preconditions should be deterministic
     │ Help: use a `pure` function instead
```
So the supported form is a `pure` helper — and `pure` *may* `say` (it is an output, not an oracle call):
the fail policy is the one place where a rejection can speak.

**Verdict.** `works` — with a `pure` helper, `on fail: give` is a real reporting channel. (The
50-line cap, not the language, is why `s1_lifecycle.forge` reports rejections only through the trace.)

**Guarantee owner.**
- The fail policy dispatch and its `give` evaluation: **runtime**, `src/runtime/agent.rs:1112-1157`
  (`FailPolicy::Give` evaluates the expression in the handler env at `:1134-1140`).
- `pure` may contain `say`: **compiler**, `src/checker/pure_checker.rs:144` walks only the *expression*
  of `Stmt::Say` for forbidden oracle/effect ops — `say` itself is not one.
- `W075` on a `task` callee: **compiler**, `src/checker/requires_checker.rs:116`.

**Principle notes.**
- *VIII Accountability*: a rejection can be made visible in the program's own output, not only in the
  trace — good, and it is the same mechanism a coordinator would use to write an operator-facing log.
- *I Honesty*: the fail policy runs before the body, so nothing in the handler can pretend the event
  was accepted — the rejection line and the missing acceptance line are the same fact.
- *V Supervision*: a `pure` helper keeps the precondition deterministic; using a `task` there is
  flagged, which is the right nudge.

**Smallest remedy.** None. The idiom is `pure note(text) -> Text { say ...; give text }` +
`requires <cond> on fail: give note("<why>")`.
