// FORGE checker coordinator
// See issues #16 (pure), #17 (states), #18 (requires), #21 (boundary), #24 (warden), #26 (uncertain)

pub mod allows_checker;
pub mod boundary_checker;
pub mod command_gate_checker;
pub mod correlate_checker;
pub mod duplicate_checker;
pub mod emit_checker;
pub mod pure_checker;
pub mod requires_checker;
pub mod resolution_checker;
pub mod schedule_checker;
pub mod spawn_checker;
pub mod states_checker;
pub mod uncertain_checker;
pub mod warden_checker;
pub mod webhook_checker;

use crate::ast::Program;
use crate::diagnostic::{sort_diagnostics, Diagnostic};

pub use crate::ast::{for_each_stmt_body, StatementBody};

pub fn check_all(program: &Program, file: &str) -> Vec<Diagnostic> {
    let mut diagnostics = vec![];

    // Pass 1: pure enforcement
    let pure_errors = pure_checker::check(program);
    diagnostics.extend(pure_errors.iter().map(|e| e.to_diagnostic(file)));

    // Pass 2: states / lifecycle enforcement
    diagnostics.extend(states_checker::check(program, file));

    // Pass 3: requires clause enforcement
    diagnostics.extend(requires_checker::check(program, file));

    // Pass 4: uncertain value enforcement (Principle I — Honesty)
    diagnostics.extend(uncertain_checker::check(program, file));

    // Pass 5: command gate enforcement (#484 — a failed command cannot be
    // overruled by an oracle verdict)
    diagnostics.extend(command_gate_checker::check(program, file));

    // Pass 6: warden policy enforcement
    diagnostics.extend(warden_checker::check(program, file));

    // Pass 7: spawn statement validation (Principle VII — Accountability)
    diagnostics.extend(spawn_checker::check(program, file));

    // Pass 8: schedule block validation (Principle I/III — honesty + token economy)
    diagnostics.extend(schedule_checker::check(program, file));

    // Pass 9: correlate block validation (Principle I/II — honesty + determinism)
    diagnostics.extend(correlate_checker::check(program, file));

    // Pass 10: webhook block validation (Principle I/IX — honesty + boundary separation)
    diagnostics.extend(webhook_checker::check(program, file));

    // Pass 11: per-agent skill allow-list enforcement (#363 / T9.2 —
    // Principle IX boundary separation per-agent).
    diagnostics.extend(allows_checker::check(program, file));

    // Pass 12: resolution — undeclared calls and impossible match patterns
    // (#496, Principle IX — checker/runtime separation).
    diagnostics.extend(resolution_checker::check(program, file));

    // Pass 13: emit outside an agent — `fn main` has no event bus
    // (#532, Principle IX — checker/runtime separation).
    diagnostics.extend(emit_checker::check(program, file));

    diagnostics.extend(duplicate_checker::check(program, file));
    // boundary_checker::check() is called separately from main.rs (multi-program signature)
    sort_diagnostics(&mut diagnostics, &[file]);
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::DiagnosticKind;
    use crate::parser::parse;

    #[test]
    fn warnings_at_one_position_have_a_fixed_order() {
        let source = "states S\n  a -> b\n  a -> c\n  a -> d\n  a -> e\n  a -> f\n";
        let program = parse(source).expect("parse failed");
        let expected: Vec<String> = ["b", "c", "d", "e", "f"]
            .into_iter()
            .map(|state| format!("terminal state `{state}` in `S` has no outgoing transitions"))
            .collect();
        // Fresh hash seeds on every call: without the sort, this order changes.
        for _ in 0..32 {
            let diagnostics = check_all(&program, "order.forge");
            assert_eq!(diagnostics.len(), expected.len(), "{diagnostics:?}");
            assert!(
                diagnostics
                    .iter()
                    .all(|d| d.kind == DiagnosticKind::Warning && d.code == "W041"),
                "{diagnostics:?}"
            );
            let messages: Vec<String> = diagnostics.into_iter().map(|d| d.message).collect();
            assert_eq!(messages, expected);
        }
    }
}
