// #886: a second `needs`/`gives` line, or `needs`/`gives` in the wrong order,
// is named at the offending clause with the combined line to write instead.

use std::process::Command;

use forge::parser::{parse, ParseError};

fn syntax_error(source: &str) -> (String, usize, usize) {
    match parse(source) {
        Err(ParseError::Syntax {
            message,
            span_start,
            span_end,
        }) => (message, span_start, span_end),
        other => panic!("expected syntax error, got {other:?}"),
    }
}

fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let before = &source[..offset];
    let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
    let col = before.rsplit('\n').next().unwrap().chars().count() + 1;
    (line, col)
}

fn assert_error_at(source: &str, line: usize, col: usize, message: &str) {
    let (actual, start, end) = syntax_error(source);
    assert_eq!(actual, message, "source:\n{source}");
    assert_eq!(line_col(source, start), (line, col), "source:\n{source}");
    assert!(end > start);
    let diag = parse(source).unwrap_err().to_diagnostic("test.forge");
    assert_eq!(diag.code, "E001");
    assert_eq!(diag.message, message);
}

#[test]
fn second_needs_names_the_fault_and_the_combined_line() {
    let source = "pure has_tag\n  needs tags: Text[]\n  needs target: Text\n  gives Text\n  do\n    give \"x\"\n";
    assert_error_at(
        source,
        3,
        3,
        "only one `needs` line: write `needs tags: Text[], target: Text`",
    );
}

#[test]
fn second_needs_in_task_flow_and_stage() {
    let task = "task t\n  needs a: Text\n\n  # second line\n  needs b: Number\n  gives Text\n  do\n    give \"x\"\n";
    assert_error_at(
        task,
        5,
        3,
        "only one `needs` line: write `needs a: Text, b: Number`",
    );

    let flow =
        "flow f\n  needs a: Text\n  needs b: Text\n  gives Text\n  stage s\n    give \"x\"\n";
    assert_error_at(
        flow,
        3,
        3,
        "only one `needs` line: write `needs a: Text, b: Text`",
    );

    let stage = "flow f\n  stage first\n    x = \"a\"\n    y = \"b\"\n  stage second\n    needs first.x\n\n    # second needs line\n    needs first.y\n    give \"b\"\n";
    assert_error_at(
        stage,
        9,
        5,
        "only one `needs` line: write `needs first.x, first.y`",
    );
}

#[test]
fn second_gives_in_task_pure_and_flow() {
    let task = "task t\n  needs a: Text\n  gives Text\n\n  # second gives line\n  gives Number\n  do\n    give \"x\"\n";
    assert_error_at(
        task,
        6,
        3,
        "only one `gives` line: write `gives Text or Number`",
    );

    let pure = "pure p\n  needs a: Text\n  gives Text\n  gives Number\n  do\n    give \"x\"\n";
    assert_error_at(
        pure,
        4,
        3,
        "only one `gives` line: write `gives Text or Number`",
    );

    let flow = "flow f\n  needs a: Text\n  gives Text\n  gives Number\n  stage s\n    give \"x\"\n";
    assert_error_at(
        flow,
        4,
        3,
        "only one `gives` line: write `gives Text or Number`",
    );
}

#[test]
fn wrong_order_in_task_pure_and_flow() {
    let task = "task t\n  gives Text\n\n  # wrong order\n  needs a: Text\n  do\n    give \"x\"\n";
    assert_error_at(
        task,
        5,
        3,
        "`needs` and `gives` are in the wrong order: write `needs a: Text` then `gives Text`",
    );

    let pure = "pure p\n  gives Text\n  needs a: Text\n  do\n    give \"x\"\n";
    assert_error_at(
        pure,
        3,
        3,
        "`needs` and `gives` are in the wrong order: write `needs a: Text` then `gives Text`",
    );

    let flow = "flow f\n  gives Text\n  needs a: Text\n  stage s\n    give \"x\"\n";
    assert_error_at(
        flow,
        3,
        3,
        "`needs` and `gives` are in the wrong order: write `needs a: Text` then `gives Text`",
    );
}

#[test]
fn all_extra_clauses_are_combined_in_order() {
    let source = "pure p\n  needs a: Text\n  needs b: Number\n  needs c: Bool\n  gives Text\n  gives Number\n  do\n    give \"x\"\n";
    assert_error_at(
        source,
        3,
        3,
        "only one `needs` line: write `needs a: Text, b: Number, c: Bool`",
    );
    let source = "pure p\n  needs a: Text\n  gives Text\n  gives Number\n  gives Bool\n  do\n    give \"x\"\n";
    assert_error_at(
        source,
        4,
        3,
        "only one `gives` line: write `gives Text or Number or Bool`",
    );
}

#[test]
fn span_covers_the_keyword_and_tabs_separate_it() {
    let source = "pure p\n  needs\ta: Text\n  needs\tb: Text\n  gives Text\n  do\n    give \"x\"\n";
    let (message, start, end) = syntax_error(source);
    assert_eq!(
        message,
        "only one `needs` line: write `needs a: Text, b: Text`"
    );
    assert_eq!(&source[start..end], "needs");
}

#[test]
fn a_repeated_line_is_suggested_once() {
    assert_error_at(
        "pure p\n  needs a: Text\n  needs a: Text\n  gives Text\n  do\n    give \"x\"\n",
        3,
        3,
        "only one `needs` line: write `needs a: Text`",
    );
}

#[test]
fn a_line_that_would_not_parse_is_never_suggested() {
    for (first, second) in [
        ("needs a: Text", "needs : Text"),
        ("needs a: Text", "needs b:"),
        ("needs a: Text", "needs b: Text,"),
        ("needs a: Text", "needs b.c"),
        ("gives Text", "gives Number or"),
        ("gives Text", "gives @"),
        ("gives Text", "needs : Text"),
    ] {
        let source = format!("pure p\n  {first}\n  {second}\n  do\n    give \"x\"\n");
        let (message, _, _) = syntax_error(&source);
        assert!(
            !message.contains("write `"),
            "{first} / {second}: {message}"
        );
    }
}

#[test]
fn other_syntax_errors_keep_message_and_position() {
    let malformed_needs = "pure p\n  needs a Text\n  do\n    give \"x\"\n";
    assert_error_at(malformed_needs, 2, 9, "expected param");

    let body_needs = "task t\n  do\n    say \"x\"\n    needs a: Text\n";
    assert_error_at(body_needs, 4, 5, "expected statement");

    let stage_gives = "flow f\n  stage s\n    gives Text\n    needs s1.x\n";
    assert_error_at(stage_gives, 3, 5, "expected statement");

    let malformed_stage_needs = "flow f\n  stage s\n    needs s1.x\n    needs s1\n    give \"x\"\n";
    assert_error_at(malformed_stage_needs, 4, 5, "expected statement");
}

#[test]
fn forge_check_and_json_report_the_same_error() {
    let dir = std::env::temp_dir().join(format!(
        "forge-needs-line-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("second_needs.forge");
    std::fs::write(
        &path,
        "pure has_tag\n  needs tags: Text[]\n  needs target: Text\n  gives Text\n  do\n    give \"x\"\n",
    )
    .expect("write program");

    let message = "only one `needs` line: write `needs tags: Text[], target: Text`";

    let human = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["check", path.to_str().unwrap()])
        .output()
        .expect("run forge check");
    assert_eq!(human.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains(message), "stderr: {stderr}");
    assert!(stderr.contains(":3:3"), "stderr: {stderr}");

    let json = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["check", "--json", path.to_str().unwrap()])
        .output()
        .expect("run forge check --json");
    assert_eq!(json.status.code(), Some(1));
    let doc: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("check --json emits one JSON document");
    let diag = &doc["data"]["diagnostics"][0];
    assert_eq!(diag["code"], "E001");
    assert_eq!(diag["message"], message);
    assert_eq!(diag["line"], 3);
    assert_eq!(diag["col"], 3);

    let _ = std::fs::remove_dir_all(&dir);
}
