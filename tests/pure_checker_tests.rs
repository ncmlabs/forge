// Tests for FORGE pure checker (issue #16)

use forge::ast::{Expr, Program, PureDecl, Span, Spanned, Stmt, TopLevel};
use forge::checker::pure_checker::{check, CheckError};
use forge::parser::parse;
use forge::resolver::{is_pure_builtin, CapabilityRegistry, PURE_BUILTINS};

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
        matches!(&errors[0], CheckError::PureCallsImpureCapability { name, capability, .. } if name == "bad" && capability == "knowledge.query")
    );
    let diag = errors[0].to_diagnostic("<test>");
    assert_eq!(diag.code, "E034");
    assert!(diag.message.contains("knowledge.query"));
}

#[test]
fn pure_rejects_knowledge_list_and_open() {
    let cases = [
        (
            "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = knowledge.list(query: q, limit: 5)\n    give result\n",
            "knowledge.list",
        ),
        (
            "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = knowledge.open(id: q, max_tokens: 10)\n    give result\n",
            "knowledge.open",
        ),
        (
            "pure bad\n  needs q: Text\n  gives Text\n  do\n    result = knowledge.supersede(id: q, content: \"new\")\n    give result\n",
            "knowledge.supersede",
        ),
    ];
    for (source, capability) in cases {
        let program = parse(source).unwrap();
        let errors = check(&program);
        assert_eq!(errors.len(), 1, "{capability}: {errors:?}");
        assert!(
            matches!(&errors[0], CheckError::PureCallsImpureCapability { name, capability: c, .. } if name == "bad" && c == capability),
            "{capability}: {errors:?}"
        );
        let diag = errors[0].to_diagnostic("<test>");
        assert_eq!(diag.code, "E034");
        assert!(diag.message.contains(capability));
    }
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
    // skill.<namespace>.<method>(...) is an LLM-mediated oracle operation.
    let source = "pure bad\n  needs x: Text\n  gives Text\n  do\n    result = skill.analyzer.run(x)\n    give result\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CheckError::PureUsesLlm { name, op, .. } if name == "bad" && *op == "skill")
    );
}

#[test]
fn pure_allows_skill_named_field() {
    let source = "pure ok\n  needs skill: Text\n  gives Text\n  do\n    give skill.name\n";
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty(), "errors: {errors:?}");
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

// ── Built-in capabilities (#759) ────────────────────────────

#[test]
fn pure_builtin_allow_list_is_exact() {
    assert_eq!(
        PURE_BUILTINS,
        &["text.to_number", "text.replace", "toml.parse", "json.parse"][..]
    );
}

fn capability_call_program(capability: &str) -> Program {
    let (namespace, method) = capability
        .split_once('.')
        .unwrap_or_else(|| panic!("capability `{capability}` is not namespace.method"));
    let span = Span { start: 0, end: 0 };
    let receiver = Spanned::new(Expr::Ident(namespace.to_string()), span);
    let method = Spanned::new(method.to_string(), span);
    let call = Spanned::new(Expr::MethodCall(Box::new(receiver), method, vec![]), span);
    let give = Spanned::new(Stmt::Give(call, vec![]), span);
    let pure = PureDecl {
        name: Spanned::new("bad".to_string(), span),
        needs: vec![],
        gives: None,
        body: vec![give],
    };
    Program {
        boundary: None,
        items: vec![Spanned::new(TopLevel::Pure(pure), span)],
    }
}

#[test]
fn pure_rejects_every_non_pure_registered_capability() {
    let registry = CapabilityRegistry::builtin();
    for capability in registry.names() {
        if is_pure_builtin(capability) {
            continue;
        }
        let program = capability_call_program(capability);
        let errors = check(&program);
        assert_eq!(
            errors.len(),
            1,
            "expected one error for capability `{capability}`, got {errors:?}"
        );
        let diag = errors[0].to_diagnostic("<test>");
        assert_eq!(
            diag.code, "E034",
            "wrong code for capability `{capability}`: {}",
            diag.message
        );
        assert!(
            diag.message.contains(capability),
            "diagnostic `{}` does not name capability `{capability}`",
            diag.message
        );
    }
}

#[test]
fn pure_rejects_every_parseable_non_pure_registered_capability_from_source() {
    let registry = CapabilityRegistry::builtin();
    for capability in registry.names() {
        if is_pure_builtin(capability) {
            continue;
        }
        let (namespace, method) = capability.split_once('.').unwrap();
        // `reason` and `classify` are keywords, so they cannot appear after a
        // dot; their language forms are covered by the PureUsesLlm tests above.
        if matches!(capability, "llm.reason" | "llm.classify") {
            continue;
        }
        let arity = registry.resolve(capability).unwrap().inputs.len();
        let args = vec!["x"; arity].join(", ");
        let source = format!(
            "pure bad\n  needs x: Text\n  gives Text\n  do\n    give {namespace}.{method}({args})\n"
        );
        let program =
            parse(&source).unwrap_or_else(|e| panic!("parse failed for `{capability}`: {e}"));
        let errors = check(&program);
        assert!(
            errors.iter().any(|error| {
                let diag = error.to_diagnostic("<test>");
                diag.code == "E034"
                    && diag.message.contains(capability)
                    && matches!(
                        error,
                        CheckError::PureCallsImpureCapability { name, .. } if name == "bad"
                    )
            }),
            "capability `{capability}` was not refused with E034 naming it: {errors:?}"
        );
    }
}

#[test]
fn pure_accepts_every_pure_registered_capability() {
    let registry = CapabilityRegistry::builtin();
    let mut accepted = 0;
    for capability in registry.names() {
        if !is_pure_builtin(capability) {
            continue;
        }
        accepted += 1;
        let (namespace, method) = capability.split_once('.').unwrap();
        let arity = registry.resolve(capability).unwrap().inputs.len();
        let args = vec!["x"; arity].join(", ");
        let source = format!(
            "pure ok\n  needs x: Text\n  gives Text\n  do\n    give {namespace}.{method}({args})\n"
        );
        let program =
            parse(&source).unwrap_or_else(|e| panic!("parse failed for `{capability}`: {e}"));
        let errors = check(&program);
        assert!(
            errors.is_empty(),
            "pure capability `{capability}` was refused: {errors:?}"
        );
    }
    assert_eq!(accepted, PURE_BUILTINS.len());
}

#[test]
fn pure_rejects_impure_capability_in_nested_positions() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "call argument",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give text.replace(data.get(x), "a", "b")
"#,
            "data.get",
        ),
        (
            "template interpolation",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give "value={data.get(x)}"
"#,
            "data.get",
        ),
        (
            "if condition",
            r#"pure bad
  needs x: Text
  gives Text
  do
    if data.get(x) == "v"
      give "yes"
    give "no"
"#,
            "data.get",
        ),
        (
            "for range",
            r#"pure bad
  needs x: Text
  gives Text
  do
    for item in data.list(x)
      say item
    give "done"
"#,
            "data.list",
        ),
        (
            "array element",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give [data.get(x)]
"#,
            "data.get",
        ),
        (
            "constructor field",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give Failure(message: data.get(x))
"#,
            "data.get",
        ),
        (
            "index expression",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give [1, 2][data.get(x)]
"#,
            "data.get",
        ),
        (
            "give metadata",
            r#"pure bad
  needs x: Text
  gives Text
  do
    give x with source: data.get(x)
"#,
            "data.get",
        ),
    ];

    for (name, source, capability) in cases {
        let program = parse(source).unwrap_or_else(|e| panic!("parse failed for {name}: {e}"));
        let errors = check(&program);
        assert_eq!(
            errors.len(),
            1,
            "{name}: expected one error, got {errors:?}"
        );
        let diag = errors[0].to_diagnostic("<test>");
        assert_eq!(diag.code, "E034", "{name}: {}", diag.message);
        assert!(
            diag.message.contains(capability),
            "{name}: diagnostic `{}` does not name `{capability}`",
            diag.message
        );
    }
}

#[test]
fn pure_rejects_impure_capability_in_when_bodies() {
    // Confidence predicates are `<ident>.<level>` (no expression), so calls
    // can only occur in the `when` and `else` bodies.
    let source = r#"pure bad
  needs x: Text
  gives Text
  do
    when x.sure -> say data.get(x)
    else -> say data.store(x, x)
    give x
"#;
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 2, "errors: {errors:?}");
    let mut capabilities: Vec<&str> = errors
        .iter()
        .map(|error| match error {
            CheckError::PureCallsImpureCapability { capability, .. } => capability.as_str(),
            other => panic!("unexpected error: {other:?}"),
        })
        .collect();
    capabilities.sort_unstable();
    assert_eq!(capabilities, ["data.get", "data.store"]);
}

#[test]
fn pure_allows_value_methods_on_namespace_named_locals() {
    let source = r#"pure shadow
  needs data: Text, text: Text, file: Text
  gives Text
  do
    give "{data.trim()}:{data.length}:{text.trim()}:{file.trim()}"
"#;
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty(), "errors: {errors:?}");
}

#[test]
fn pure_allows_value_methods_and_properties() {
    let source = r#"pure methods
  needs xs: Number[], s: Text
  gives Text
  do
    a = xs.len()
    b = xs.count()
    c = xs.contains(1)
    d = xs.any(1)
    e = xs.all_same()
    f = xs.first()
    g = xs.none(2)
    h = xs.join(",")
    i = s.lower()
    j = s.upper()
    k = s.trim()
    l = s.split(",")
    give "{a}{b}{c}{d}{e}{f}{g}{h}{i}{j}{k}{l}{xs.length}{s.length}"
"#;
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert!(errors.is_empty(), "errors: {errors:?}");
}

#[test]
fn pure_rejects_flow_and_pool_calls_with_kind() {
    let source = r#"flow helper_flow
  needs x: Text
  stage pass
    give x

pool helper_pool
  workers: Worker * 1
  strategy: fastest

agent Worker
  on start
    say "work"

pure bad
  needs x: Text
  gives Text
  do
    a = helper_flow(x)
    b = helper_pool(x)
    c = helper_pool.send("go", x)
    give c
"#;
    let program = parse(source).unwrap();
    let errors = check(&program);
    assert_eq!(errors.len(), 3, "errors: {errors:?}");
    let calls: Vec<(&str, &str, &str)> = errors
        .iter()
        .map(|error| match error {
            CheckError::PureCallsTask {
                name, kind, callee, ..
            } => (name.as_str(), *kind, callee.as_str()),
            other => panic!("unexpected error: {other:?}"),
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("bad", "flow", "helper_flow"),
            ("bad", "pool", "helper_pool"),
            ("bad", "pool", "helper_pool"),
        ]
    );
    for error in &errors {
        let diag = error.to_diagnostic("<test>");
        assert_eq!(diag.code, "E033");
        assert!(diag.message.contains("flow") || diag.message.contains("pool"));
    }
}
