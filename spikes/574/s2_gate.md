# s2_gate — can a failed deterministic check block verification when the reviewer is confident?

**Question.** With `verdict = reason "is revision A2 correct?"` (mock answers at confidence 0.85 =
`.sure`) and `check = command ["false"]` / `["true"]`, does branching on `check.success` before
dispatching `verdict` make the failed check block verification?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_gate.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s2_gate.forge
```

**Observed output.**
```
$ forge check spikes/574/s2_gate.forge
OK
$ FORGE_MOCK=1 forge run spikes/574/s2_gate.forge
check failed + reviewer sure -> unverified
check passed + reviewer sure -> verified
```
(`check exit=0`, `run exit=0`; the reviewer verdict is the same `.sure` mock answer in both cases, so the
only difference is the command's exit status.)

**Verdict.** `works` — as written. The gate is real but **syntactic**: the compiler forces a branch on
`check.success` before `check.stdout` may reach a prompt, and it does not inspect what the branches
decide. See `s2_gate_branch_lie.md` for the same program shape with a dishonest `else`.

**Guarantee owner.**
- The review task's verdict comes from `reason`, so its confidence is the runtime's confidence
  estimate: **runtime**, `src/llm/mod.rs:131-149` (0.85 base). The `if check.success` decision is
  **author-owned logic**; the compiler only guarantees that the *dispatch exists* before the field is
  read (`src/checker/command_gate_checker.rs:142-166` clears the gate on a read of `.success`, and
  `:89-95`/`:106-130` reject a `give`/`reason` that reads the field first).
- The check's own verdict is deterministic: `command` derives confidence from the exit status
  (0.9 on exit 0, 0.3 otherwise) — `src/runtime/executor.rs:3004-3006`, documented in
  `docs/forge-reference.md` §17.

**Principle notes.**
- *I Honesty*: the reviewer's `.sure` is a mock answer (0.85); it is never asked to outweigh the
  command. The program's final text is produced by the deterministic branch, not by the oracle — the
  right shape per #431.
- *IX Boundary*: deterministic code (exit status) decides; the oracle only gets to speak inside a
  deterministic branch. This probe is the boundary done right.
- *III Economy*: two mock `reason` calls per probe run (one per variant, both in `fn main`); under
  `FORGE_MOCK=1` the token count and cost are zero.

**Smallest remedy.** None for this probe. If the intent is to guarantee the *outcome* rather than the
branch shape, that is a different (and unsolved) problem: see `s2_gate_branch_lie.md`.
