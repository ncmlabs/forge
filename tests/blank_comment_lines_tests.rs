// #868: blank lines and comment lines mean nothing between any two
// lines of a program. The indentation of a comment line does not
// matter, and a body still ends where the indentation ends.

use forge::ast::{FnMainDecl, Pattern, Stmt, TaskBody, TopLevel};
use forge::parser::parse;

// ── Helpers ──────────────────────────────────────────────────

/// Drop `span: Span { start, end }` blocks (own-line or inline) from a
/// Debug dump, so two parses of the same program compare equal when
/// only positions moved.
fn strip_spans(debug: &str) -> String {
    let mut out = String::new();
    let mut rest = debug;
    while let Some(pos) = rest.find("span: Span {") {
        let after = pos + "span: Span {".len();
        let close = after + rest[after..].find('}').expect("Span block closes");
        let line_start = rest[..pos].rfind('\n').map_or(0, |i| i + 1);
        let (from, to) = if rest[line_start..pos].trim().is_empty() {
            // Own field line: drop the whole line, comma included.
            let to = close + 1 + usize::from(rest[close + 1..].starts_with(','));
            (line_start, to)
        } else {
            // Inline field: drop the preceding comma with it.
            let mut from = pos;
            while from > 0 && rest.as_bytes()[from - 1] == b' ' {
                from -= 1;
            }
            if from > 0 && rest.as_bytes()[from - 1] == b',' {
                from -= 1;
            }
            (from, close + 1)
        };
        out.push_str(&rest[..from]);
        rest = &rest[to..];
    }
    out.push_str(rest);
    out
}

/// Insert a blank line and a comment line between every two lines.
/// Comment indentation cycles through empty, i1, i4, three spaces and a
/// tab, to pin that a comment line's indentation does not matter.
fn insert_between(src: &str) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let indents = ["", "  ", "        ", "   ", "\t"];
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(line);
        out.push('\n');
        if i + 1 < lines.len() {
            out.push('\n');
            out.push_str(indents[i % indents.len()]);
            out.push_str("# note\n");
        }
    }
    out
}

fn assert_same_ast(src: &str) {
    let plain = parse(src).unwrap_or_else(|e| panic!("plain program does not parse: {e}\n{src}"));
    let inserted_src = insert_between(src);
    let inserted = parse(&inserted_src).unwrap_or_else(|e| {
        panic!("inserted program does not parse: {e}\nsource:\n{inserted_src}")
    });
    assert_eq!(
        strip_spans(&format!("{plain:#?}")),
        strip_spans(&format!("{inserted:#?}")),
        "AST changed by blank/comment lines\nplain:\n{src}\ninserted:\n{inserted_src}"
    );
}

fn main_body(src: &str) -> Vec<forge::ast::Spanned<Stmt>> {
    let prog = parse(src).unwrap_or_else(|e| panic!("parse failed:\n{}\nsource:\n{}", e, src));
    match &prog.items[0].node {
        TopLevel::FnMain(FnMainDecl { body, .. }) => body.clone(),
        other => panic!("expected FnMain, got {:?}", other),
    }
}

// ── Every declaration with several lines ─────────────────────

#[test]
fn task_needs_gives_do_and_if_fails() {
    assert_same_ast(
        "task greet\n  needs name: Text\n  gives Text\n  do\n    say \"hi {name}\"\n    give name\n  if fails\n    give \"fallback\"\n",
    );
}

#[test]
fn task_is() {
    assert_same_ast("task compose_it\n  is classify_intent >> route_to_handler >> send_response\n");
}

#[test]
fn pure_needs_gives_do() {
    assert_same_ast(
        "pure valid_move\n  needs board: Text[9], cell: Number\n  gives Bool\n  do\n    if cell >= 0\n      give true\n    else\n      give false\n",
    );
}

#[test]
fn flow_with_stages() {
    assert_same_ast(
        "flow research\n  needs topic: Text\n  gives Report\n  stage gather\n    web_results = search topic\n  stage synthesize\n    needs gather.*\n    draft = reason \"synthesize: {gather.*}\"\n  stage verify\n    needs synthesize.draft\n    checked = reason \"fact-check: {synthesize.draft}\"\n    give Report(checked)\n",
    );
}

#[test]
fn agent_with_memory_on_requires_and_if_stuck() {
    assert_same_ast(
        "agent room\n  lifecycle: RoomLifecycle\n  memory\n    board: Text[9]\n    turn: Number\n  on move(player: Text, cell: Number)\n    requires lifecycle == playing on fail: silent\n    requires cell >= 0 on fail: log\n    say player\n  if stuck for 3 turns\n    escalate to human\n",
    );
}

#[test]
fn agent_with_requires_only_handler() {
    assert_same_ast(
        "agent guard\n  on start\n    requires true on fail: crash\n    requires 1 == 1\n",
    );
}

#[test]
fn agent_with_blocks() {
    assert_same_ast(
        "agent helper\n  knowledge store: \"ks\"\n    max_entries: 100\n    retention: 30d\n  allows skill.llm.*\n  timer idle_check: 2min\n  schedule review\n    when: daily at \"09:00\"\n    mode: wake\n    emit: ReviewDue\n  correlate on Mention.thread_ts\n    mode: wake\n    emit: Mention\n  webhook inbound\n    mode: spawn\n    emit: Inbound\n  subscribe Mention where category == \"chat\"\n  warden_override\n    on stuck: nudge, self\n  on start\n    say \"ready\"\n",
    );
}

#[test]
fn pool_states_type_event_and_contract() {
    assert_same_ast(
        "pool workers\n  workers: SearchAgent * 3\n  strategy: fastest\n  timeout: 10s\n  fallback: CachedSearch\n",
    );
    assert_same_ast("states RoomLifecycle\n  waiting -> playing when players_full\n  playing -> done when winner_found\n");
    assert_same_ast("type MoveRequest\n  room_id: Text\n  cell: Number\n  token: Text\n");
    assert_same_ast("event MoveEvent\n  room_id: Text\n  player: Text\n  cell: Number\n");
    assert_same_ast("contract Researcher\n  can search(query: Text) -> Results\n  can summarize(sources: Results) -> Summary\n");
}

#[test]
fn system_with_use_and_wiring() {
    assert_same_ast(
        "system pipeline\n  use\n    ingestion: DataIngestor\n    analysis: Researcher\n  ingestion >> analysis\n",
    );
}

#[test]
fn fn_main_with_nested_blocks() {
    assert_same_ast(
        "fn main\n  x = 2\n  if x == 2\n    for i in [1, 2]\n      if i == 2\n        say \"two\"\n      else\n        say \"other\"\n  else\n    say \"no\"\n",
    );
}

#[test]
fn boundary_use_and_import() {
    assert_same_ast("#! boundary: server\nuse\n  llm.reason\n  web.search\n");
    assert_same_ast(
        "import knowledge from \"./core.forge\" as core\ntask t\n  do\n    say \"hi\"\n",
    );
}

// ── Nested blocks, before else, between when and match arms ──

#[test]
fn blank_and_comment_lines_before_else_and_between_when_lines() {
    // `when` with an arrow on the same line, blanks before `else`.
    let body = main_body(
        "fn main\n  when r.sure -> say \"sure\"\n\n  # next clause\n  when r.unsure -> say \"unsure\"\n\n  else -> say \"unknown\"\n",
    );
    assert_eq!(body.len(), 1);
    match &body[0].node {
        Stmt::When(w) => {
            assert_eq!(w.clauses.len(), 2);
            assert!(w.else_body.is_some());
        }
        other => panic!("expected When, got {:?}", other),
    }
    let body = main_body(
        "fn main\n  if true\n    say \"then\"\n\n  # else branch\n  else\n    say \"else\"\n",
    );
    assert_eq!(body.len(), 1);
    assert!(
        matches!(&body[0].node, Stmt::IfElse(b) if b.else_body.as_ref().is_some_and(|v| v.len() == 1))
    );
}

#[test]
fn blank_and_comment_lines_between_match_arms() {
    let body = main_body(
        "fn main\n  match label\n    Question -> say \"q\"\n\n    # statement arm\n    Statement -> say \"s\"\n\n    _ -> say \"other\"\n",
    );
    match &body[0].node {
        Stmt::Match(m) => {
            assert_eq!(m.arms.len(), 3);
            assert!(matches!(m.arms[2].node.pattern.node, Pattern::Wildcard));
        }
        other => panic!("expected Match, got {:?}", other),
    }
}

#[test]
fn blank_lines_do_not_extend_a_body() {
    // Trailing blank/comment lines before the next declaration belong
    // to neither body.
    let prog = parse(
        "task one\n  do\n    say \"one\"\n\n\n# between\n\ntask two\n  do\n    say \"two\"\n",
    )
    .unwrap();
    assert_eq!(prog.items.len(), 2);
    let TopLevel::Task(first) = &prog.items[0].node else {
        panic!("expected first Task");
    };
    let TaskBody::Do(body) = &first.body.node else {
        panic!("expected Do");
    };
    assert_eq!(body.len(), 1);
    // A statement after blank lines at i1 is a new fn main statement,
    // not part of the `if` above it.
    let body = main_body("fn main\n  if true\n    say \"in\"\n\n  say \"after\"\n");
    assert_eq!(body.len(), 2);
}

#[test]
fn a_decl_span_ends_at_its_last_content_line() {
    let src = "task t\n  do\n    say \"x\"\n\n\n# note\n\ntask u\n  do\n    say \"y\"\n";
    let prog = parse(src).unwrap();
    let last_nl = src.find('x').unwrap() + 2; // just past the closing quote
    let expected_end = src[last_nl..].find('\n').unwrap() + last_nl + 1;
    assert_eq!(prog.items[0].span.end, expected_end);
}

// ── Endpoints at normal indentation ───────────────────────────

fn endpoint_body(src: &str) -> Vec<forge::ast::Spanned<Stmt>> {
    let prog = parse(src).unwrap_or_else(|e| panic!("parse failed:\n{}\nsource:\n{}", e, src));
    match &prog.items[0].node {
        TopLevel::Endpoint(ep) => ep.body.clone(),
        other => panic!("expected Endpoint, got {:?}", other),
    }
}

#[test]
fn endpoint_if_else_if_else_at_normal_indentation() {
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  if req == \"a\"\n    give \"a\"\n  else if req == \"b\"\n    give \"b\"\n  else\n    give \"other\"\n",
    );
    assert_eq!(body.len(), 1);
    match &body[0].node {
        Stmt::IfElse(b) => {
            assert_eq!(b.then_body.len(), 1);
            assert_eq!(b.else_ifs.len(), 1);
            assert!(b.else_body.as_ref().is_some_and(|v| v.len() == 1));
        }
        other => panic!("expected IfElse, got {:?}", other),
    }
}

#[test]
fn endpoint_for_match_and_when_at_normal_indentation() {
    let body = endpoint_body("endpoint hi(req: Text) -> Text\n  for i in [1, 2]\n    say i\n");
    assert!(matches!(&body[0].node, Stmt::For(f) if f.body.len() == 1));
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  match label\n    Question -> say \"q\"\n    _ -> say \"other\"\n",
    );
    assert!(matches!(&body[0].node, Stmt::Match(m) if m.arms.len() == 2));
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  when req.sure -> give \"sure\"\n  when req.unsure -> give \"unsure\"\n  else -> give \"unknown\"\n",
    );
    assert_eq!(body.len(), 1, "consecutive whens are one block");
    assert!(
        matches!(&body[0].node, Stmt::When(w) if w.clauses.len() == 2 && w.else_body.is_some())
    );
}

#[test]
fn endpoint_old_indentation_still_parses() {
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  if req == \"a\"\n      give \"a\"\n    else\n      give \"other\"\n",
    );
    assert!(
        matches!(&body[0].node, Stmt::IfElse(b) if b.then_body.len() == 1 && b.else_body.as_ref().is_some_and(|v| v.len() == 1))
    );
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  when req.sure -> give \"sure\"\n    else -> give \"unknown\"\n",
    );
    assert!(
        matches!(&body[0].node, Stmt::When(w) if w.clauses.len() == 1 && w.else_body.is_some())
    );
    let body = endpoint_body(
        "endpoint hi(req: Text) -> Text\n  match label\n      Question -> say \"q\"\n      _ -> say \"other\"\n",
    );
    assert!(matches!(&body[0].node, Stmt::Match(m) if m.arms.len() == 2));
}

#[test]
fn endpoint_with_blank_and_comment_lines() {
    assert_same_ast(
        "endpoint hi(req: Text) -> Text\n  if req == \"a\"\n    give \"a\"\n  else\n    give \"other\"\n  for i in [1]\n    say i\n",
    );
}

#[test]
fn blocks_with_no_lines_still_parse() {
    // A blank line used to satisfy these repetitions by itself, so a
    // handler-less agent, a stage-less flow and a statement-less stage
    // parsed only when a blank line followed. Blank lines mean
    // nothing, so the same programs parse without one.
    parse("agent worker\n  subscribe ping\n\nwarden boss\n  manages [worker]\n").unwrap();
    parse("agent worker\n  subscribe ping\nwarden boss\n  manages [worker]\n").unwrap();
    parse("flow f\n  needs x: Text\n\ntask t\n  do\n    say \"hi\"\n").unwrap();
    parse("flow f\n  stage one\n    needs other.*\n  stage two\n    say \"hi\"\n").unwrap();
}

// ── End of file ───────────────────────────────────────────────

#[test]
fn comment_or_blank_line_last_with_and_without_a_newline() {
    for suffix in [
        "",
        "\n",
        "\n\n",
        "\n# end",
        "\n# end\n",
        "\n   ",
        "\n\n# end",
        "\n   # end",
    ] {
        parse(&format!("fn main\n  say \"x\"\n{suffix}"))
            .unwrap_or_else(|e| panic!("suffix {suffix:?} failed: {e}"));
    }
    parse("# only a comment").unwrap();
    parse("# only a comment\n").unwrap();
    parse("\n\n").unwrap();
    parse("   ").unwrap();
    // A content line without a newline is still an error, as before.
    assert!(parse("fn main\n  say \"x\"").is_err());
}

#[test]
fn boundary_directive_stays_on_line_1() {
    let prog = parse("#! boundary: server\n\nfn main\n  say \"x\"\n").unwrap();
    assert!(prog.boundary.is_some());
    // After a blank line the directive is a comment, as before.
    let prog = parse("\n#! boundary: server\nfn main\n  say \"x\"\n").unwrap();
    assert!(prog.boundary.is_none());
    let prog = parse("# note\n#! boundary: server\nfn main\n  say \"x\"\n").unwrap();
    assert!(prog.boundary.is_none());
}

// ── Strings ───────────────────────────────────────────────────

#[test]
fn hash_and_blank_lines_inside_a_multiline_string() {
    let body =
        main_body("fn main\n  say \"a # not a comment\n\nb {x}\"\n\n  # between\n  say \"next\"\n");
    match &body[0].node {
        Stmt::Say(expr) => match &expr.node {
            forge::ast::Expr::Template(parts) => {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match &p.node {
                        forge::ast::TemplatePart::Text(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(text, "a # not a comment\n\nb ");
            }
            other => panic!("expected Template, got {:?}", other),
        },
        other => panic!("expected Say, got {:?}", other),
    }
    assert_eq!(body.len(), 2);
}

// ── Errors after blank lines stay at their place ──────────────

#[test]
fn mistakes_after_a_blank_line_are_reported_at_their_place() {
    for (src, line) in [
        ("fn main\n  say \"x\"\n\n  say 1 +\n", 4),
        ("fn main\n  say \"x\"\n\n   say \"y\"\n", 4),
        ("task t\n  do\n    say \"x\"\n\n     say \"y\"\n", 5),
        ("fn main\n  if true\n\n    say 1 +\n", 4),
    ] {
        let err = parse(src).expect_err("mistake must fail");
        let diag = err.to_diagnostic("main.forge");
        assert_eq!(diag.code, "E001");
        let got = src[..diag.span.start].matches('\n').count() + 1;
        assert_eq!(
            got, line,
            "error must point at the mistake: {diag:?}\nsource:\n{src}"
        );
    }
}

// ── Parse time ────────────────────────────────────────────────

#[test]
fn twenty_thousand_blank_or_comment_lines_stay_fast() {
    let src = format!(
        "fn main\n  say \"a\"\n{}\n  say \"b\"\n",
        "\n# note\n".repeat(10_000)
    );
    let start = std::time::Instant::now();
    parse(&src).expect("20k blank/comment lines must parse");
    assert!(
        start.elapsed().as_secs() < 5,
        "parse took {:?}",
        start.elapsed()
    );

    let src = format!("fn main\n  say \"a\"\n{}\n  say 1 +\n", "\n".repeat(20_000));
    let err = parse(&src).expect_err("mistake after blank lines must fail");
    let diag = err.to_diagnostic("main.forge");
    assert_eq!(src[..diag.span.start].matches('\n').count() + 1, 20_004);
}
