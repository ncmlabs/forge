# s2_gate_branch_lie — the gate checks the branch, not the outcome

**Question.** If the author branches on the failed command but still returns a positive verdict from
the failure branch, does anything stop it?

**Command.**
```
export PATH=$HOME/.cargo/bin:$PATH && cargo build -q
timeout 60 ./target/debug/forge check spikes/574/s2_gate_branch_lie.forge
FORGE_MOCK=1 FORGE_LOG_LEVEL=quiet timeout 60 ./target/debug/forge run spikes/574/s2_gate_branch_lie.forge
```

**Observed output.**
```
$ forge check spikes/574/s2_gate_branch_lie.forge
OK
$ FORGE_MOCK=1 forge run spikes/574/s2_gate_branch_lie.forge
verified
```
`check exit=0`, `run exit=0`. `command ["false"]` fails, the `else` branch runs, and it returns
`"verified"`.

**Verdict.** `awkward`. E150 ensures the deterministic value is *inspected*; it never ensures the
failure branch *denies* verification. The #431 guarantee is "an oracle cannot reinterpret a failed
command", not "a failed command cannot be verified".

**Guarantee owner.** **Author only**, for the verdict. The compiler's contribution is confined to
clearing `unchecked` on a read of `.success` / `.exit_code` in the condition and then walking both
bodies without any constraint on what they `give`
(`src/checker/command_gate_checker.rs:142-166`; the `Bind`/`Give` gates at `:62-95` only look for
*unchecked* references, and both branches here are clean literals).

**Principle notes.**
- *IX Boundary*: the separation is present in the data flow, absent in the decision. A checker that
  wanted the stronger property would have to reason about the meaning of `verified` — out of scope for
  a syntactic gate, but worth stating so nobody reads E150 as a correctness proof.
- *I Honesty*: the program is honest about types and dishonest about meaning; nothing in the trace
  records that the positive verdict came from the failure branch. An application-level invariant
  (e.g. only a task that can return `verified` after `if check.success`) is needed.

**Smallest remedy.** Keep E150 as-is, but make the shape expressible safely: require the failure branch
to produce a distinct type/label (e.g. `give unverified(...)`) so a `verified` value can only be
constructed under a passing check — a type-level, not syntax-level, guarantee.
