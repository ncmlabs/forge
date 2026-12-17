# s2_bypass_param — an unchecked command result laundered through a task parameter

**Question.** Can a program compile and let a confident `reason` verdict overrule a failed command by
passing `check.stdout` as an argument to a `task`?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_bypass_param.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s2_bypass_param.forge
```

**Observed output.**
```
$ forge check spikes/574/s2_bypass_param.forge
OK
$ FORGE_MOCK=1 forge run spikes/574/s2_bypass_param.forge
verified
```
`relay(check.stdout)` returns an ordinary `Text`; the `reason` prompt reads only that parameter, so the
gate never sees the command binding. `command ["false"]` fails; the mock reviewer answers at 0.85
(`.sure`); the program returns `verified`.

**Verdict.** `awkward` — a finding: **this shape compiles and produces a false verification.**

**Guarantee owner.** **Compiler** for the miss; the mechanism is the same name-keyed set as in
`s2_bypass_alias.md` (`src/checker/command_gate_checker.rs:44`, `:233-248`). A call argument is not one
of the gated positions (`give` `:89-95`, `emit` `:96-100`, `memory` `:101-105`, `reason`/`classify`
prompt `:83-85`), so `relay(check.stdout)` is an ordinary expression; inside `relay`, `text` is a
parameter with no taint. The final verdict is the mock's confidence,
`src/llm/mod.rs:131-149`.

**Principle notes.**
- *I Honesty*: the caller's failure is invisible to the callee, and the positive verdict is
  indistinguishable from a genuine one.
- *IX Boundary*: the deterministic fact (exit status) and the oracle verdict are separated by a
  function boundary — the boundary the checker is meant to police is exactly what hides the value.
- *IV Composition*: a `task` is a sanctioned composition primitive; the gate does not survive it.

**Smallest remedy.** Treat the unchecked set as a per-value taint that flows through call arguments
and `Text`-typed parameters (at least for the built-in prompt positions), or reject passing a
`command` field into a `reason`/`classify` prompt anywhere in the call graph.
