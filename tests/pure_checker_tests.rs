// Tests for FORGE pure checker (issue #16)

use forge::checker::pure_checker::{check, CheckError};
use forge::parser::parse;

// ── Rejection tests ─────────────────────────────────────────

#[test]
fn pure_rejects_reason() {
    let source =
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    result = reason x\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "reason")
    );
}

#[test]
fn pure_rejects_classify() {
    let source = "pure bad\n  needs msg: Text\n  gives Text\n  do\n    result = classify msg into [\"a\", \"b\"]\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "classify")
    );
}

#[test]
fn pure_rejects_search() {
    let source =
        "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = search q\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "search")
    );
}

#[test]
fn pure_rejects_recall() {
    let source =
        "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = recall q\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "recall")
    );
}

#[test]
fn pure_rejects_knowledge_query() {
    let source = "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = knowledge.query(query: q, max_tokens: 10)\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "knowledge.query")
    );
}

#[test]
fn pure_rejects_try_or() {
    let source = "pure bad\n  needs x: Text\n  gives Text\n  do\n    result = try x or \"fallback\"\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors
        .iter()
        .any(|e| matches!(e, CheckError::PureUsesTryOr { name, .. } if name == "bad")));
}

#[test]
fn pure_rejects_escalate() {
    let source =
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    escalate to human\n    give x\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(matches!(&errors[0], CheckError::PureEscalates { name, .. } if name == "bad"));
}

#[test]
fn pure_rejects_call_to_task() {
    let source = "\
task stochastic_thing\n  needs x: Text\n  gives Text\n  do\n    give reason x\n\
\npure bad\n  needs x: Text\n  gives Text\n  do\n    result = stochastic_thing(x)\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureCallsTask { name, callee, .. } if name == "bad" && callee == "stochastic_thing")
    );
}

// ── Acceptance tests ────────────────────────────────────────

#[test]
fn pure_allows_arithmetic() {
    let source = "pure add\n  needs a: Number, b: Number\n  gives Number\n  do\n    give a + b\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty());
}

#[test]
fn pure_allows_call_to_pure() {
    let source = "\
pure helper\n  needs x: Number\n  gives Number\n  do\n    give x + 1\n\
\npure caller\n  needs x: Number\n  gives Number\n  do\n    result = helper(x)\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty());
}

// ── Nesting and multiple-error tests ────────────────────────

#[test]
fn pure_rejects_reason_nested_in_if() {
    let source = "pure bad\n  needs x: Text\n  gives Text\n  do\n    if x == \"go\"\n      result = reason x\n      give result\n    else\n      give x\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "reason")
    );
}

#[test]
fn pure_rejects_reason_nested_in_for() {
    let source = "pure bad\n  needs items: Text\n  gives Text\n  do\n    for item in items\n      say reason item\n    give items\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "reason")
    );
}

#[test]
fn pure_reports_all_violations() {
    let source = "pure bad\n  needs x: Text\n  gives Text\n  do\n    a = reason x\n    b = search x\n    escalate to human\n    give a\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 3);
}

#[test]
fn pure_rejects_exec() {
    let source =
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    result = exec x\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "exec")
    );
}

#[test]
fn pure_rejects_session() {
    let source = "pure bad\n  gives Text\n  do\n    result = session \"code-review\" prompt \"review this\"\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "session")
    );
}

#[test]
fn multiple_pure_fns_all_checked() {
    let source = "\
pure bad1\n  needs x: Text\n  gives Text\n  do\n    give reason x\n\
\npure bad2\n  needs x: Text\n  gives Text\n  do\n    give search x\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 2);
    let names: Vec<&str> = errors
        .iter()
        .map(|e| match e {
            CheckError::PureUsesLlm { name, .. } => name.as_str(),
            _ => "",
        })
        .collect();
    assert!(names.contains(&"bad1"));
    assert!(names.contains(&"bad2"));
}

#[test]
fn pure_rejects_skill_call() {
    // skill.X is an LLM-mediated oracle operation — must be rejected in pure functions.
    let source = "pure bad\n  needs x: Text\n  gives Text\n  do\n    result = skill.analyzer\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "skill")
    );
}

// ── Side-effect statements (#593) ───────────────────────────

struct RefusedStmt {
    statement: &'static str,
    name: &'static str,
    code: &'static str,
}

const REFUSED_STMTS: &[RefusedStmt] = &[
    RefusedStmt {
        statement: "emit Ping(n: 1)",
        name: "emit",
        code: "E034",
    },
    RefusedStmt {
        statement: "forward x to \"target\"",
        name: "forward",
        code: "E034",
    },
    RefusedStmt {
        statement: "memory.count = 1",
        name: "memory update",
        code: "E034",
    },
    RefusedStmt {
        statement: "transition to active",
        name: "transition",
        code: "E034",
    },
    RefusedStmt {
        statement: "start timer_a",
        name: "start timer",
        code: "E034",
    },
    RefusedStmt {
        statement: "cancel timer_a",
        name: "cancel timer",
        code: "E034",
    },
    RefusedStmt {
        statement: "reset timer_a",
        name: "reset timer",
        code: "E034",
    },
    RefusedStmt {
        statement: "retire",
        name: "retire",
        code: "E034",
    },
    RefusedStmt {
        statement: "learn \"fact\"",
        name: "learn",
        code: "E030",
    },
    RefusedStmt {
        statement: "spawn Worker",
        name: "spawn",
        code: "E030",
    },
    RefusedStmt {
        statement: "escalate to human",
        name: "escalate",
        code: "E032",
    },
];

fn assert_refused(source: &str, case: &RefusedStmt) {
    let program =
        parse(source).unwrap_or_else(|e| panic!("parse failed for `{}`: {e}", case.statement));
    let errors = check(&program);
    assert_eq!(
        errors.len(),
        1,
        "expected one error for `{}`, got {errors:?}",
        case.statement
    );
    let diag = errors[0].to_diagnostic("<test>");
    assert_eq!(
        diag.code, case.code,
        "wrong code for `{}`: {}",
        case.statement, diag.message
    );
    assert!(
        diag.message.contains(case.name),
        "diagnostic `{}` does not name `{}`",
        diag.message,
        case.name
    );
}

fn direct_source(statement: &str) -> String {
    format!("pure bad\n  needs x: Text\n  gives Text\n  do\n    {statement}\n    give x\n")
}

fn if_source(statement: &str) -> String {
    format!(
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    if x == \"go\"\n      {statement}\n    give x\n"
    )
}

fn for_source(statement: &str) -> String {
    format!(
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    for item in x\n      {statement}\n    give x\n"
    )
}

fn when_source(statement: &str) -> String {
    format!(
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    when x.sure -> {statement}\n    give x\n"
    )
}

fn match_source(statement: &str) -> String {
    format!(
        "pure bad\n  needs x: Text\n  gives Text\n  do\n    match x\n      _ -> {statement}\n    give x\n"
    )
}

#[test]
fn pure_rejects_issue_593_emit() {
    let source = "\
event Ping
  n: Number

pure side_effect
  needs n: Number
  gives Text
  do
    emit Ping(n: n)
    give \"done\"

agent a
  subscribe Ping
  on start
    x = side_effect(1)
    say \"called={x}\"
  on Ping(n: Number)
    say \"ping_received={n}\"
    retire

system s
  use
    one: a
";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1, "errors: {errors:?}");
    let diag = errors[0].to_diagnostic("<test>");
    assert_eq!(diag.code, "E034");
    assert!(diag.message.contains("side_effect"));
    assert!(diag.message.contains("emit"));
    assert_eq!(
        diag.span.start,
        source.find("emit Ping").unwrap(),
        "diagnostic should point at the emit statement"
    );
}

#[test]
fn pure_rejects_every_refused_statement() {
    for case in REFUSED_STMTS {
        assert_refused(&direct_source(case.statement), case);
    }
}

#[test]
fn pure_rejects_refused_statements_nested_in_if() {
    for case in REFUSED_STMTS {
        assert_refused(&if_source(case.statement), case);
    }
}

#[test]
fn pure_rejects_refused_statements_nested_in_for() {
    for case in REFUSED_STMTS {
        assert_refused(&for_source(case.statement), case);
    }
}

#[test]
fn pure_rejects_refused_statements_nested_in_when() {
    for case in REFUSED_STMTS {
        // `when` arms take inline statements; memory updates and spawn do not parse there.
        if matches!(case.name, "memory update" | "spawn") {
            continue;
        }
        assert_refused(&when_source(case.statement), case);
    }
}

#[test]
fn pure_rejects_refused_statements_nested_in_match() {
    for case in REFUSED_STMTS {
        // `match` arms take inline statements; memory updates and spawn do not parse there.
        if matches!(case.name, "memory update" | "spawn") {
            continue;
        }
        assert_refused(&match_source(case.statement), case);
    }
}

#[test]
fn pure_allows_bindings_say_branches_and_loop() {
    let source = "\
pure allowed
  needs items: Text[], flag: Bool
  gives Text
  do
    count = 0
    for item in items
      if flag and item == \"x\"
        count = count + 1
      else
        say item
    when flag.sure -> say \"sure\"
    else -> say \"not sure\"
    match count
      _ -> say \"counted\"
    give \"done\"
";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty(), "errors: {errors:?}");
}
