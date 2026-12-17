# s2_gate_rejected — the shortcut E150 refuses

**Question.** Does the compiler refuse a program that feeds the output of an unchecked `command`
result into a `reason` verdict (the #431 shape)?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_gate_rejected.forge
```

**Observed output.** Verbatim (`exit=1`):
```
[E150] Error: command result `check` used before checking `check.success`
   ╭─[ spikes/574/s2_gate_rejected.forge:8:15 ]
   │
 8 │     verdict = reason "the check reported: {check.stdout}. Is revision A2 correct?"
   │               ──────────────────────────────────┬─────────────────────────────────
   │                                                 ╰─────────────────────────────────── this decision may overrule a failed command
   │
   │ Help: branch on x.success (or x.exit_code) first; inside the failure branch an oracle may explain the failure, not decide it
```
The program cannot be run: `forge run` refuses it up front (`exit=1`), ending with
`run blocked: 1 error(s); nothing was executed`.

**Verdict.** `works` — for the direct shape. The rule is name-based, so two indirections launder the
same value past it; those are recorded as separate findings (`s2_bypass_alias.md`,
`s2_bypass_param.md`, `s2_bypass_template.md`).

**Guarantee owner.** **Compiler**, `src/checker/command_gate_checker.rs`:
`command` bindings enter an `unchecked` name set (`:44`, `:62-88`); `give` (`:89-95`), `emit` (`:96-100`),
`memory` assignment (`:101-105`) and a `reason`/`classify` result bound to a name (`:81-85`) are gated by
`collect_unchecked_refs` (`:233-248`), which matches the **base identifier name** of the expression.

**Principle notes.**
- *I Honesty* / *#431*: the error message states the intent exactly — "an oracle may explain the
  failure, not decide it".
- *IX Boundary*: the rule keeps the oracle out of the deterministic verdict for the direct data flow.
  It cannot see through a renamed copy, which is the boundary's known limit (documented in
  `docs/forge-reference.md` §17 "Limitations of the static rule").
- *VI Self-reference*: the diagnostic is actionable (names the variable, the field, and the fix).

**Smallest remedy.** None for this probe; the bypass class is addressed in the bypass findings
(track the value, not the name — e.g. propagate unchecked-ness through `Bind` of a field expression).
