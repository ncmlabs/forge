// #863: block statements in `fn main` at normal indentation.
// A block in fn main continues two spaces deeper than its first line
// (bodies at i2); the old i3/i2 indentation keeps parsing unchanged.

use forge::ast::{FnMainDecl, Pattern, Stmt, TopLevel};
use forge::config::ForgeConfig;
use forge::diagnostic::DiagnosticKind;
use forge::llm::registry::ProviderRegistry;
use forge::parser::parse;
use forge::runtime::confidence::ConfidentValue;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use std::sync::Arc;

fn main_body(src: &str) -> Vec<forge::ast::Spanned<Stmt>> {
    let prog = parse(src).unwrap_or_else(|e| panic!("parse failed:\n{}\nsource:\n{}", e, src));
    match &prog.items[0].node {
        TopLevel::FnMain(FnMainDecl { body, .. }) => body.clone(),
        other => panic!("expected FnMain, got {:?}", other),
    }
}

fn mock_registry() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config()).expect("mock registry"),
    )
}

async fn run_program(source: &str) -> (Result<ConfidentValue, RuntimeError>, Vec<String>) {
    let program = parse(source).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_stdout_echo(false)
        .with_source(source.to_string());
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result, outputs)
}

fn check_errors(src: &str) -> Vec<forge::diagnostic::Diagnostic> {
    let program = parse(src).expect("parse failed");
    forge::checker::check_all(&program, "main.forge")
        .into_iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Error))
        .collect()
}

// ── Each form at normal indentation ──────────────────────────

#[test]
fn for_loop_in_fn_main_at_normal_indentation() {
    let body = main_body("fn main\n  for x in [1, 2]\n    say x\n");
    assert_eq!(body.len(), 1);
    match &body[0].node {
        Stmt::For(f) => {
            assert_eq!(f.binding.node, "x");
            assert_eq!(f.body.len(), 1);
            assert!(matches!(f.body[0].node, Stmt::Say(_)));
        }
        other => panic!("expected For, got {:?}", other),
    }
}

#[test]
fn if_else_if_else_in_fn_main_at_normal_indentation() {
    let body = main_body(
        "fn main\n  x = 2\n  if x == 1\n    say \"one\"\n  else if x == 2\n    say \"two\"\n  else\n    say \"other\"\n",
    );
    assert_eq!(body.len(), 2);
    match &body[1].node {
        Stmt::IfElse(b) => {
            assert_eq!(b.then_body.len(), 1);
            assert_eq!(b.else_ifs.len(), 1);
            assert_eq!(b.else_ifs[0].1.len(), 1);
            assert!(b.else_body.as_ref().is_some_and(|v| v.len() == 1));
        }
        other => panic!("expected IfElse, got {:?}", other),
    }
}

#[test]
fn match_with_several_arms_in_fn_main_at_normal_indentation() {
    let body = main_body(
        "fn main\n  match result\n    Ok(v) -> say v\n    Err(_) -> say \"err\"\n    _ -> say \"other\"\n",
    );
    match &body[0].node {
        Stmt::Match(m) => {
            assert_eq!(m.arms.len(), 3);
            assert!(
                matches!(m.arms[0].node.pattern.node, Pattern::Constructor(ref n, _) if n == "Ok")
            );
            assert!(matches!(m.arms[2].node.pattern.node, Pattern::Wildcard));
        }
        other => panic!("expected Match, got {:?}", other),
    }
}

#[test]
fn when_else_in_fn_main_at_normal_indentation() {
    let body = main_body(
        "fn main\n  when result.sure -> say \"sure\"\n  when result.unsure -> say \"unsure\"\n  else -> say \"unknown\"\n",
    );
    assert_eq!(body.len(), 1, "consecutive whens are one block");
    match &body[0].node {
        Stmt::When(w) => {
            assert_eq!(w.clauses.len(), 2);
            assert!(w.else_body.is_some());
        }
        other => panic!("expected When, got {:?}", other),
    }
}

#[test]
fn consecutive_whens_in_fn_main_are_one_block_and_first_match_wins() {
    let body = main_body(
        "fn main\n  when result.sure -> say \"first\"\n  when result.sure -> say \"second\"\n  else -> say \"unknown\"\n",
    );
    assert_eq!(body.len(), 1);
    match &body[0].node {
        Stmt::When(w) => assert_eq!(w.clauses.len(), 2),
        other => panic!("expected one When block, got {:?}", other),
    }
}

#[test]
fn spawn_options_in_fn_main_at_normal_indentation() {
    let body =
        main_body("fn main\n  spawn greeter as \"greeter\"\n    with memory topic: \"hi\"\n");
    match &body[0].node {
        Stmt::Spawn(s) => {
            assert_eq!(s.template.node, "greeter");
            assert_eq!(s.options.len(), 1);
        }
        other => panic!("expected Spawn, got {:?}", other),
    }
}

// ── Nesting ──────────────────────────────────────────────────

#[test]
fn nested_for_if_when_in_fn_main() {
    let body = main_body(
        "fn main\n  for i in [1]\n    if true\n      when result.sure -> say \"sure\"\n      else -> say \"unknown\"\n",
    );
    match &body[0].node {
        Stmt::For(f) => match &f.body[0].node {
            Stmt::IfElse(b) => {
                assert!(matches!(b.then_body[0].node, Stmt::When(_)));
            }
            other => panic!("expected IfElse inside for, got {:?}", other),
        },
        other => panic!("expected For, got {:?}", other),
    }
}

#[test]
fn deepest_nesting_in_fn_main() {
    // i1 -> i2 -> i3 -> i4: one block more than in a task, which starts at i2.
    let body = main_body("fn main\n  if true\n    for i in [7]\n      if true\n        say i\n");
    match &body[0].node {
        Stmt::IfElse(b) => match &b.then_body[0].node {
            Stmt::For(f) => assert!(matches!(f.body[0].node, Stmt::IfElse(_))),
            other => panic!("expected For, got {:?}", other),
        },
        other => panic!("expected IfElse, got {:?}", other),
    }
    let body =
        main_body("fn main\n  for i in [7]\n    if true\n      for j in [8]\n        say i\n");
    assert!(matches!(body[0].node, Stmt::For(_)));
}

// ── Old and mixed indentation keep working ───────────────────

#[test]
fn old_indentation_still_parses_with_the_same_shape() {
    // Old: body at i3, else at i2.
    let body = main_body(
        "fn main\n  x = 1\n  if x == 1\n      say \"one\"\n    else\n      say \"low\"\n",
    );
    match &body[1].node {
        Stmt::IfElse(b) => {
            assert_eq!(b.then_body.len(), 1);
            assert!(b.else_body.as_ref().is_some_and(|v| v.len() == 1));
        }
        other => panic!("expected IfElse, got {:?}", other),
    }
    let body = main_body("fn main\n  for x in [1]\n      say x\n");
    assert!(matches!(&body[0].node, Stmt::For(f) if f.body.len() == 1));
    let body = main_body(
        "fn main\n  when result.sure -> say \"sure\"\n    when result.unsure -> say \"unsure\"\n    else -> say \"unknown\"\n",
    );
    match &body[0].node {
        Stmt::When(w) => {
            assert_eq!(w.clauses.len(), 2);
            assert!(w.else_body.is_some());
        }
        other => panic!("expected one When block, got {:?}", other),
    }
    let body =
        main_body("fn main\n  match result\n      Ok(v) -> say v\n      _ -> say \"other\"\n");
    assert!(matches!(&body[0].node, Stmt::Match(m) if m.arms.len() == 2));
    // Old spawn options at i3.
    let body =
        main_body("fn main\n  spawn greeter as \"greeter\"\n      with memory topic: \"hi\"\n");
    assert!(matches!(&body[0].node, Stmt::Spawn(s) if s.options.len() == 1));
}

/// Lines as (indent, is_else) -> clauses per block and whether it has `else`.
fn when_blocks(lines: &[(usize, bool)]) -> Option<Vec<(usize, bool)>> {
    let mut src = String::from("fn main\n");
    for (indent, is_else) in lines {
        let head = if *is_else { "else" } else { "when r.sure" };
        src += &format!("{}{head} -> say \"x\"\n", " ".repeat(*indent));
    }
    let program = parse(&src).ok()?;
    let TopLevel::FnMain(main) = &program.items[0].node else {
        panic!("expected fn main");
    };
    let block = |s: &forge::ast::Spanned<Stmt>| match &s.node {
        Stmt::When(w) => (w.clauses.len(), w.else_body.is_some()),
        other => panic!("expected When, got {other:?}"),
    };
    Some(main.body.iter().map(block).collect())
}

#[test]
fn a_line_at_the_old_indentation_starts_an_old_when_block() {
    let (w, e) = (false, true);
    for (lines, blocks) in [
        // Same level: one block.
        (vec![(2, w), (2, w), (2, w)], vec![(3, false)]),
        (vec![(2, w), (2, w), (2, e)], vec![(2, true)]),
        // Old form: the blocks are the ones they always were.
        (vec![(2, w), (4, w), (4, e)], vec![(2, true)]),
        (vec![(2, w), (4, w), (2, w)], vec![(2, false), (1, false)]),
        (vec![(2, w), (2, w), (4, e)], vec![(1, false), (1, true)]),
        (
            vec![(2, w), (2, w), (4, w), (4, e)],
            vec![(1, false), (2, true)],
        ),
        (
            vec![(2, w), (4, e), (2, w), (4, e)],
            vec![(1, true), (1, true)],
        ),
    ] {
        assert_eq!(when_blocks(&lines), Some(blocks), "{lines:?}");
    }
    // One block does not mix the two forms.
    assert_eq!(when_blocks(&[(2, w), (4, w), (2, e)]), None);
}

#[test]
fn error_names_no_indent_level() {
    for src in [
        "fn main\n  else\n    say 1\n",
        "fn main\n  if true\n    if true\n      if true\n        else\n",
    ] {
        let err = parse(src).expect_err("else without if");
        let message = err.to_diagnostic("main.forge").message;
        assert!(message.ends_with("expected statement"), "{message}");
    }
}

#[test]
fn when_else_may_keep_its_old_place_and_if_else_may_not_mix() {
    // `when` at i1 with `else` at i2.
    let body =
        main_body("fn main\n  when result.sure -> say \"sure\"\n    else -> say \"unknown\"\n");
    assert_eq!(body.len(), 1);
    assert!(
        matches!(&body[0].node, Stmt::When(w) if w.clauses.len() == 1 && w.else_body.is_some())
    );
    // `if` body at i2 with `else` at i2 is neither the new nor the old form.
    assert!(parse("fn main\n  if true\n    say \"then\"\n    else\n    say \"else\"\n").is_err());
}

// ── Comments, blank lines, error location ────────────────────

#[test]
fn trailing_comment_inside_fn_main_block() {
    main_body("fn main\n  if true # pick\n    say \"x\" # done\n");
    main_body("fn main\n  when result.sure -> say \"sure\" # hit\n  else -> say \"unknown\"\n");
}

#[test]
fn blank_and_comment_lines_inside_blocks_parse() {
    // #868: blank and comment lines mean nothing between any two lines.
    let body = main_body("fn main\n  if true\n\n    # pick one\n    say \"x\"\n");
    assert_eq!(body.len(), 1);
    let prog = parse("task t\n  do\n    say \"x\"\n\n    # next\n    say \"y\"\n").unwrap();
    let TopLevel::Task(task) = &prog.items[0].node else {
        panic!("expected Task");
    };
    let forge::ast::TaskBody::Do(body) = &task.body.node else {
        panic!("expected Do body");
    };
    assert_eq!(body.len(), 2);
}

#[test]
fn parse_error_inside_fn_main_body_is_reported_at_its_place() {
    let src = "fn main\n  if true\n    say 1 +\n";
    let err = parse(src).expect_err("bad body must fail");
    let diag = err.to_diagnostic("main.forge");
    assert_eq!(diag.code, "E001");
    let line = src[..diag.span.start].matches('\n').count() + 1;
    assert_eq!(
        line, 3,
        "error must point at the body line, not the block: {diag:?}"
    );
}

// ── Checkers see the new statements ──────────────────────────

#[test]
fn uncertain_value_in_fn_main_if_block_is_an_error() {
    let errs = check_errors(
        "use\n  llm.reason\n\nfn main\n  result = reason \"hi\"\n  if true\n    give result\n",
    );
    assert!(
        errs.iter().any(|d| d.code == "E020"),
        "expected unhandled-uncertain error, got: {errs:?}"
    );
}

#[test]
fn command_gate_in_fn_main_if_block_is_an_error() {
    let errs = check_errors(
        "use\n  llm.classify\n\nfn main\n  tests = command [\"cargo\", \"test\"] timeout 10m\n  if true\n    verdict = classify \"Did tests pass? Output: {tests.stdout}\" into [\"pass\", \"fail\"]\n    say verdict\n",
    );
    assert!(
        errs.iter().any(|d| d.code == "E150"),
        "expected command-gate error, got: {errs:?}"
    );
}

#[test]
fn purity_rule_applies_through_a_fn_main_block() {
    // The impure `pure` is only reachable through the new `for` block;
    // on the base the program does not parse at all.
    let errs = check_errors(
        "use\n  llm.reason\n\npure bad\n  needs x: Text\n  gives Text\n  do\n    give reason \"think {x}\"\n\nfn main\n  for i in [1]\n    say bad(\"hi\")\n",
    );
    assert!(
        errs.iter().any(|d| d.code == "E030"),
        "expected purity error, got: {errs:?}"
    );
}

// ── Runtime ──────────────────────────────────────────────────

#[tokio::test]
async fn first_consecutive_when_in_fn_main_wins_at_runtime() {
    let (result, outputs) = run_program(
        "use\n  llm.reason\n\nfn main\n  result = reason \"say hi\"\n  when result.sure -> say \"first\"\n  when result.sure -> say \"second\"\n  else -> say \"unknown\"\n",
    )
    .await;
    result.expect("run must succeed");
    assert_eq!(outputs, vec!["first".to_string()]);
}

#[tokio::test]
async fn nested_fn_main_blocks_run() {
    let (result, outputs) = run_program(
        "fn main\n  for x in [1, 2]\n    if x == 2\n      say \"two\"\n    else\n      say \"other\"\n",
    )
    .await;
    result.expect("run must succeed");
    assert_eq!(outputs, vec!["other".to_string(), "two".to_string()]);
}

#[tokio::test]
async fn deepest_fn_main_nesting_runs() {
    let (result, outputs) =
        run_program("fn main\n  if true\n    for i in [7]\n      if true\n        say i\n").await;
    result.expect("run must succeed");
    assert_eq!(outputs, vec!["7".to_string()]);
}

#[tokio::test]
async fn old_indented_fn_main_block_still_runs() {
    let (result, outputs) =
        run_program("fn main\n  if true\n      say \"old\"\n    else\n      say \"low\"\n").await;
    result.expect("run must succeed");
    assert_eq!(outputs, vec!["old".to_string()]);
}

#[test]
fn trace_sees_fn_main_block_statements() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("main.forge");
    std::fs::write(&file, "fn main\n  for x in [1, 2]\n    say x\n").expect("write source");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["trace", file.to_str().unwrap()])
        .env("FORGE_MOCK", "1")
        .output()
        .expect("run forge trace");
    assert!(
        output.status.success(),
        "trace failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains('1')
            && String::from_utf8_lossy(&output.stdout).contains('2'),
        "trace output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn forge_build_dry_run_accepts_fn_main_block_statements() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("main.forge");
    std::fs::write(
        &file,
        "fn main\n  for x in [1, 2]\n    if x == 2\n      say \"two\"\n    else\n      say \"other\"\n",
    )
    .expect("write source");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["build", "--dry-run", file.to_str().unwrap()])
        .output()
        .expect("run forge build --dry-run");
    assert!(
        output.status.success(),
        "build --dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn endpoints_follow_the_same_rule() {
    let body = |src: &str| match &parse(src).expect("parse").items[0].node {
        TopLevel::Endpoint(e) => e.body.clone(),
        other => panic!("expected endpoint, got {other:?}"),
    };
    let head = "#! boundary: server\nendpoint e(q: Text) -> Text\n";
    let new = body(&format!(
        "{head}  if q == \"a\"\n    give \"x\"\n  else\n    give q\n"
    ));
    let old = body(&format!(
        "{head}  if q == \"a\"\n      give \"x\"\n    else\n      give q\n"
    ));
    for b in [new, old] {
        assert!(matches!(&b[0].node, Stmt::IfElse(i) if i.else_body.is_some()));
    }
    let whens = body(&format!(
        "{head}  when q.sure -> give q\n  when q.unsure -> give \"b\"\n  else -> give \"c\"\n"
    ));
    assert!(
        matches!(&whens[0].node, Stmt::When(w) if w.clauses.len() == 2 && w.else_body.is_some())
    );
}
