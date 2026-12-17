# s2_bypass_alias — an unchecked command result laundered through a variable

**Question.** Can a program compile and let a confident `reason` verdict overrule a failed command by
copying `check.stdout` into a plain variable first?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_bypass_alias.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s2_bypass_alias.forge
```

**Observed output.**
```
$ forge check spikes/574/s2_bypass_alias.forge
OK
$ FORGE_MOCK=1 forge run spikes/574/s2_bypass_alias.forge
unchecked stdout:
verified
```
`command ["false"]` fails; the mock reviewer answers at 0.85 (`.sure`); the program returns
`verified`. The `say` line is the same unchecked read, and it is allowed (it is not a decision).

**Verdict.** `awkward` — a finding: **this shape compiles and produces a false verification.**

**Guarantee owner.** **Compiler** for the refusal that did *not* happen, and the reason is visible in
`src/checker/command_gate_checker.rs`: the gate tracks a set of **names** (`unchecked`, `:44`), a bind
of a non-command expression simply removes the *new* name from that set (`:77-86`), and
`collect_unchecked_refs` only reports identifiers that are still in the set (`:233-248`). `check` is
still unchecked; `out` was never in the set. The `say` arm is deliberately ungated (`:172-173`).
The run-time consequence is decided by the mock's confidence, `src/llm/mod.rs:131-149`.

**Principle notes.**
- *I Honesty*: a failed command is presented as a verified revision — the exact #431 failure mode the
  gate exists to prevent, one assignment away.
- *IX Boundary*: the boundary is enforced by syntax, so a semantically identical program crosses it.
- *VIII Accountability*: the trace shows the `.sure` branch was taken, but nothing records that the
  prompt it decided on came from a failed command.

**Smallest remedy.** Propagate unchecked-ness through assignment of a field expression
(`out = check.stdout` should put `out` in the `unchecked` set) and through templates/constructor
fields, rather than keying on the single binding name.
