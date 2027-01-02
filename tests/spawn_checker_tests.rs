//! FORGE spawn checker tests (#871): all statement bodies are walked.

use forge::checker::spawn_checker;
use forge::diagnostic::{Diagnostic, DiagnosticKind};
use forge::parser::parse;

fn warnings(src: &str) -> Vec<Diagnostic> {
    let program = parse(src).expect("parse must succeed");
    spawn_checker::check(&program, "test.forge")
        .into_iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Warning))
        .collect()
}

#[test]
fn w080_covers_endpoints_and_if_stuck() {
    let src = "\
#! boundary: server

agent worker
  on start
    say \"work\"

endpoint kick() -> Text
  spawn worker
  give \"ok\"

agent boss
  on start
    say \"ok\"
  if stuck for 3 turns
    spawn worker
";
    let warns = warnings(src);
    assert_eq!(warns.len(), 2, "got: {warns:?}");
    assert!(warns
        .iter()
        .all(|d| d.code == "W080" && d.message.contains("worker")));
}
