// `if stuck` runs in the environment of the handler that just gave or ended,
// not in a join over every handler.

use forge::checker::uncertain_checker::check;
use forge::diagnostic::Diagnostic;
use forge::parser::parse;

fn diags(src: &str) -> Vec<Diagnostic> {
    let program = parse(src).unwrap_or_else(|e| panic!("parse failed: {e}\n{src}"));
    check(&program, "test.forge")
}

fn e020(src: &str) -> Vec<Diagnostic> {
    diags(src)
        .into_iter()
        .filter(|d| d.code == "E020")
        .collect()
}

#[test]
fn stuck_checks_each_handler_exit_state_separately() {
    let src = r#"
agent a
  on start
    a = reason "x"
    b = a
    say a
  on ping
    a = reason "x"
    b = "clean"
    say b
  if stuck for 3 turns
    when a.sure -> give b
    else -> give "unknown"
"#;
    let ds = diags(src);
    assert!(ds.is_empty(), "unexpected diagnostics: {ds:?}");
}

#[test]
fn stuck_command_gate_survives_a_second_handler_without_the_command() {
    let src = r#"
agent a
  on start
    r = command "true"
    say r
  on ping
    say "ok"
  if stuck for 3 turns
    if r.success
      give r
"#;
    let ds = diags(src);
    assert!(ds.is_empty(), "unexpected diagnostics: {ds:?}");
}

#[test]
fn stuck_reports_one_e020_when_one_handler_leaves_a_name_unchecked() {
    let src = r#"
agent a
  on start
    a = reason "x"
    say a
  on ping
    a = reason "x"
    when a.sure -> say a
    else -> say "no"
  if stuck for 3 turns
    give a
"#;
    let ds = e020(src);
    assert_eq!(ds.len(), 1, "expected one E020: {ds:?}");
    assert!(ds[0].message.contains("`a`"), "{ds:?}");
}

#[test]
fn stuck_reports_each_diagnostic_once() {
    let src = r#"
agent a
  on start
    a = reason "x"
    say a
  on ping
    a = reason "y"
    say a
  if stuck for 3 turns
    give a
"#;
    assert_eq!(e020(src).len(), 1, "one diagnostic per source site");
}

#[test]
fn stuck_ignores_a_handler_that_ends_with_retire() {
    let src = r#"
agent a
  on start
    a = reason "x"
    say a
    retire
  on ping
    say "clean"
  if stuck for 3 turns
    give a
"#;
    let ds = e020(src);
    assert!(ds.is_empty(), "retire must not seed if stuck: {ds:?}");
}

#[test]
fn stuck_without_handlers_checks_fresh_state_once() {
    let src = r#"
agent a
  if stuck for 3 turns
    give reason "x"
"#;
    let ds = diags(src);
    assert_eq!(
        ds.iter().filter(|d| d.code == "E021").count(),
        1,
        "expected one E021: {ds:?}"
    );
}
