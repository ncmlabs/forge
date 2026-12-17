# s2_bypass_template — an unchecked command result laundered through a template binding

**Question.** Can a program compile and let a confident `reason` verdict overrule a failed command by
interpolating `check.stdout` into a `Text` first?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_bypass_template.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s2_bypass_template.forge
```

**Observed output.**
```
$ forge check spikes/574/s2_bypass_template.forge
OK
$ FORGE_MOCK=1 forge run spikes/574/s2_bypass_template.forge
verified
```
`report = "the check reported: {check.stdout}"` builds a new `Text`; the prompt then reads `{report}`.
`command ["false"]` fails; the mock reviewer answers at 0.85 (`.sure`); the program returns `verified`.

**Verdict.** `awkward` — a finding: **this shape compiles and produces a false verification**, and it is
the smallest of the three (one extra bind, no helper).

**Guarantee owner.** **Compiler** for the miss. Template interpolation is an ordinary expression; the
gate only inspects the four gated statement positions (`src/checker/command_gate_checker.rs:83-105`)
and only for names still in the `unchecked` set (`:44`, `:233-248`). Assigning the template result to
`report` clears nothing about `check` and adds nothing about `report`, so the prompt is clean. The
verdict itself is the mock's confidence, `src/llm/mod.rs:131-149`.

**Principle notes.**
- *I Honesty*: string interpolation is presented in-program as formatting, but here it is the taint
  laundromat — the failed command's output becomes "just text".
- *IX Boundary*: the same root cause as the variable and parameter bypasses: the rule is a name-level
  gate over the source text, not a value-level taint.
- *VIII Accountability*: nothing in the trace links the `.sure` verdict back to the failed command.

**Smallest remedy.** Extend the unchecked set to any binding whose expression *mentions* an unchecked
name (template, interpolation, field access), which covers this file and `s2_bypass_alias.forge` with
one rule; propagate through call arguments for `s2_bypass_param.forge`.
