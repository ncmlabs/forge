// Values derived from other values keep the lowest confidence of what they
// used (#851). All-sure inputs keep today's result, confidence and source.

use std::collections::HashMap;
use std::sync::Arc;

use forge::ast::{
    ConfLevel, ConfidencePred, ElseClause, Expr, Span, Spanned, Stmt, TemplatePart, TopLevel,
    WhenBlock, WhenClause,
};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::AgentProcess;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::{EventBus, EventPayload};
use forge::runtime::executor::RuntimeError;
use forge::runtime::verification::{extract_implicit_claims, ClaimKind};
use forge::types::ConfidenceSource;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock response")),
    );
    Arc::new(registry)
}

async fn dispatch_event(
    source: &str,
    event: &str,
    params: HashMap<String, ConfidentValue>,
) -> ConfidentValue {
    let program = forge::parser::parse(source).expect("parse should succeed");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent in program");
    let agent = AgentProcess::new(
        agent_decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );
    agent
        .dispatch(event, params)
        .await
        .expect("dispatch should succeed")
        .expect("handler should return a value")
}

fn params(
    pairs: impl IntoIterator<Item = (&'static str, ConfidentValue)>,
) -> HashMap<String, ConfidentValue> {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

fn sure(value: Value) -> ConfidentValue {
    ConfidentValue::deterministic(value)
}

fn unsure(value: Value, confidence: f32) -> ConfidentValue {
    ConfidentValue::from_llm(value, confidence)
}

fn sure_text(text: &str) -> ConfidentValue {
    sure(Value::Text(text.to_string()))
}

fn unknown_text(text: &str) -> ConfidentValue {
    ConfidentValue::unknown(Value::Text(text.to_string()))
}

fn unknown_number(number: f64) -> ConfidentValue {
    ConfidentValue::unknown(Value::Number(number))
}

fn text_of(value: &ConfidentValue) -> &str {
    match &value.value {
        Value::Text(text) => text,
        other => panic!("expected Text, got {other:?}"),
    }
}

fn sure_bool(value: bool) -> ConfidentValue {
    sure(Value::Bool(value))
}

fn unknown_bool(value: bool) -> ConfidentValue {
    ConfidentValue::unknown(Value::Bool(value))
}

fn spanned<T>(node: T) -> Spanned<T> {
    Spanned::new(node, Span { start: 0, end: 0 })
}

// ── list[i] and record[key] ─────────────────────────────────────────────────

const INDEX_SOURCE: &str = r#"type Cfg
  x: Text

agent worker
  on list_index(items: Text[], idx: Number)
    v = items[idx]
    when v.sure -> give "sure"
    else -> give "not-sure"

  on record_index(cfg: Cfg, key: Text)
    v = cfg[key]
    when v.sure -> give "sure"
    else -> give "not-sure"

  on list_value(items: Text[], idx: Number)
    give items[idx]
"#;

fn text_array(items: Vec<ConfidentValue>) -> ConfidentValue {
    sure(Value::Array(items))
}

fn config_record(confidence: f32) -> ConfidentValue {
    let mut fields = HashMap::new();
    fields.insert("x".to_string(), sure_text("present"));
    unsure(Value::Record(fields), confidence)
}

#[tokio::test]
async fn indexing_caps_the_item_by_the_index_or_key() {
    let items = || text_array(vec![sure_text("a"), sure_text("b")]);

    for (name, idx, expected) in [
        ("unsure index", unsure(Value::Number(0.0), 0.7), "not-sure"),
        ("unknown index", unknown_number(0.0), "not-sure"),
        ("sure index", sure(Value::Number(0.0)), "sure"),
    ] {
        let result = dispatch_event(
            INDEX_SOURCE,
            "list_index",
            params([("items", items()), ("idx", idx)]),
        )
        .await;
        assert_eq!(text_of(&result), expected, "list[{name}]");
    }

    // The list's own confidence does not lower the selected item.
    let container_unsure = dispatch_event(
        INDEX_SOURCE,
        "list_index",
        params([
            ("items", unsure(Value::Array(vec![sure_text("a")]), 0.3)),
            ("idx", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&container_unsure), "sure");

    let unknown_item = dispatch_event(
        INDEX_SOURCE,
        "list_index",
        params([
            ("items", text_array(vec![unknown_text("a")])),
            ("idx", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&unknown_item), "not-sure");

    for (name, key, expected) in [
        (
            "unsure key",
            unsure(Value::Text("x".into()), 0.7),
            "not-sure",
        ),
        (
            "unknown key",
            ConfidentValue::unknown(Value::Text("x".into())),
            "not-sure",
        ),
        ("sure key", sure_text("x"), "sure"),
    ] {
        let result = dispatch_event(
            INDEX_SOURCE,
            "record_index",
            params([("cfg", config_record(1.0)), ("key", key)]),
        )
        .await;
        assert_eq!(text_of(&result), expected, "record[{name}]");
    }

    // The record's own confidence does not lower the selected field.
    let record_container_unsure = dispatch_event(
        INDEX_SOURCE,
        "record_index",
        params([("cfg", config_record(0.3)), ("key", sure_text("x"))]),
    )
    .await;
    assert_eq!(text_of(&record_container_unsure), "sure");

    // A missing key is empty Text, capped by the key's confidence.
    let missing_unknown = dispatch_event(
        INDEX_SOURCE,
        "record_index",
        params([
            ("cfg", config_record(1.0)),
            (
                "key",
                ConfidentValue::unknown(Value::Text("missing".into())),
            ),
        ]),
    )
    .await;
    assert_eq!(text_of(&missing_unknown), "not-sure");
    let missing_sure = dispatch_event(
        INDEX_SOURCE,
        "record_index",
        params([("cfg", config_record(1.0)), ("key", sure_text("missing"))]),
    )
    .await;
    assert_eq!(text_of(&missing_sure), "sure");

    let value = dispatch_event(
        INDEX_SOURCE,
        "list_value",
        params([("items", items()), ("idx", sure(Value::Number(0.0)))]),
    )
    .await;
    assert_eq!(text_of(&value), "a");
    assert_eq!(value.confidence, Some(1.0));
    assert_eq!(value.source, ConfidenceSource::Deterministic);

    let selected_from_unsure_container = dispatch_event(
        INDEX_SOURCE,
        "list_value",
        params([
            ("items", unsure(Value::Array(vec![sure_text("a")]), 0.3)),
            ("idx", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&selected_from_unsure_container), "a");
    assert_eq!(selected_from_unsure_container.confidence, Some(1.0));
    assert_eq!(
        selected_from_unsure_container.source,
        ConfidenceSource::Deterministic
    );
}

// ── memory.field[i] = value ─────────────────────────────────────────────────

const MEMORY_SOURCE: &str = r#"agent worker
  memory
    cells: Text[]

  on update(a: Text, idx: Number)
    memory.cells = ["x", "y"]
    memory.cells[idx] = a
    c = memory.cells
    when c.sure -> give "sure"
    else -> give "not-sure"

  on item(a: Text, idx: Number)
    memory.cells = ["x", "y"]
    memory.cells[idx] = a
    give memory.cells[0]

  on recover(a: Text)
    memory.cells = ["x", "y"]
    memory.cells[0] = a
    memory.cells[0] = "sure"
    c = memory.cells
    when c.sure -> give "sure"
    else -> give "not-sure"

  on cells(a: Text)
    memory.cells = ["x", "y"]
    memory.cells[0] = a
    give memory.cells
"#;

#[tokio::test]
async fn indexed_memory_update_takes_lowest_item_and_index_confidence() {
    for (name, a, idx, expected) in [
        (
            "unknown index",
            sure_text("a"),
            unknown_number(0.0),
            "not-sure",
        ),
        (
            "unsure index",
            sure_text("a"),
            unsure(Value::Number(0.0), 0.7),
            "not-sure",
        ),
        (
            "unknown value",
            unknown_text("a"),
            sure(Value::Number(0.0)),
            "not-sure",
        ),
        (
            "unsure value",
            unsure(Value::Text("a".into()), 0.7),
            sure(Value::Number(0.0)),
            "not-sure",
        ),
        ("all sure", sure_text("a"), sure(Value::Number(0.0)), "sure"),
    ] {
        let result =
            dispatch_event(MEMORY_SOURCE, "update", params([("a", a), ("idx", idx)])).await;
        assert_eq!(text_of(&result), expected, "{name}");
    }

    // The stored item is capped by the index confidence.
    let item = dispatch_event(
        MEMORY_SOURCE,
        "item",
        params([("a", sure_text("a")), ("idx", unknown_number(0.0))]),
    )
    .await;
    assert_eq!(text_of(&item), "a");
    assert_eq!(item.confidence, None);
    assert_eq!(item.source, ConfidenceSource::Unknown);

    // Overwriting the doubtful item with a sure one makes the list sure again.
    let recovered =
        dispatch_event(MEMORY_SOURCE, "recover", params([("a", unknown_text("a"))])).await;
    assert_eq!(text_of(&recovered), "sure");

    for (a, expected) in [
        (unknown_text("a"), None),
        (unsure(Value::Text("a".into()), 0.7), Some(0.7)),
    ] {
        let cells = dispatch_event(MEMORY_SOURCE, "cells", params([("a", a)])).await;
        assert_eq!(cells.confidence, expected);
        let Value::Array(items) = &cells.value else {
            panic!("expected Array, got {:?}", cells.value);
        };
        assert_eq!(items[0].confidence, expected);
        assert_eq!(items[1].confidence, Some(1.0));
    }
}

// ── winning_lines(cells) ────────────────────────────────────────────────────

// ── Whole memory record (`memory`) ───────────────────────────────────────────

const MEMORY_WHOLE_SOURCE: &str = r#"agent worker
  memory
    doubtful: Text
    sure: Text

  on whole(a: Text, b: Text)
    memory.doubtful = a
    memory.sure = b
    when memory.sure -> give "sure"
    else -> give "not-sure"

  on alias(a: Text, b: Text)
    memory.doubtful = a
    memory.sure = b
    m = memory
    when m.sure -> give "sure"
    else -> give "not-sure"

  on rendered(a: Text, b: Text)
    memory.doubtful = a
    memory.sure = b
    t = "{memory}"
    when t.sure -> give "sure"
    else -> give "not-sure"

  on given(a: Text, b: Text)
    memory.doubtful = a
    memory.sure = b
    give memory

  on field(a: Text, b: Text)
    memory.doubtful = a
    memory.sure = b
    v = memory.sure
    when v.sure -> give "field-sure"
    else -> give "field-not-sure"
"#;

#[tokio::test]
async fn whole_memory_takes_lowest_field_confidence() {
    for (name, a, expected) in [
        (
            "doubtful field",
            unsure(Value::Text("d".into()), 0.7),
            "not-sure",
        ),
        ("unknown field", unknown_text("d"), "not-sure"),
        ("all sure", sure_text("d"), "sure"),
    ] {
        for handler in ["whole", "alias", "rendered"] {
            let result = dispatch_event(
                MEMORY_WHOLE_SOURCE,
                handler,
                params([("a", a.clone()), ("b", sure_text("s"))]),
            )
            .await;
            assert_eq!(text_of(&result), expected, "{handler} with {name}");
        }

        let given = dispatch_event(
            MEMORY_WHOLE_SOURCE,
            "given",
            params([("a", a.clone()), ("b", sure_text("s"))]),
        )
        .await;
        let Value::Record(fields) = &given.value else {
            panic!("expected Record, got {:?}", given.value);
        };
        assert_eq!(fields["doubtful"].confidence, a.confidence, "{name}");
        assert_eq!(fields["sure"].confidence, Some(1.0), "{name}");
        match name {
            "doubtful field" => {
                assert_eq!(given.confidence, Some(0.7));
                assert_eq!(given.source, ConfidenceSource::Derived(0.7));
            }
            "unknown field" => {
                assert_eq!(given.confidence, None);
                assert_eq!(given.source, ConfidenceSource::Unknown);
            }
            "all sure" => {
                assert_eq!(given.confidence, Some(1.0));
                assert_eq!(given.source, ConfidenceSource::Deterministic);
            }
            _ => unreachable!(),
        }
    }

    // Reading one field keeps that field's own confidence.
    assert_eq!(
        text_of(
            &dispatch_event(
                MEMORY_WHOLE_SOURCE,
                "field",
                params([("a", unknown_text("d")), ("b", sure_text("s"))])
            )
            .await
        ),
        "field-sure"
    );
    assert_eq!(
        text_of(
            &dispatch_event(
                MEMORY_WHOLE_SOURCE,
                "field",
                params([("a", sure_text("d")), ("b", unknown_text("s"))])
            )
            .await
        ),
        "field-not-sure"
    );
}

// ── memory.field in a transition condition ───────────────────────────────────

const TRANSITION_MEMORY_SOURCE: &str = r#"states Life
  idle -> busy when memory.ready
  busy -> idle

agent worker
  lifecycle: Life
  memory
    ready: Bool
    note: Text

  on go(note: Text, ready: Bool)
    memory.note = note
    memory.ready = ready
    transition to busy
    give "moved"
"#;

async fn dispatch_with_states(
    source: &str,
    event: &str,
    params: HashMap<String, ConfidentValue>,
) -> (Result<Option<ConfidentValue>, RuntimeError>, String) {
    let program = forge::parser::parse(source).expect("parse should succeed");
    let states_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::States(states) => Some(states.clone()),
            _ => None,
        })
        .expect("states in program");
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent in program");
    let agent = AgentProcess::new(
        agent_decl,
        Some(&states_decl),
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    );
    let result = agent.dispatch(event, params).await;
    let state = agent
        .context()
        .lock()
        .unwrap()
        .state_machine
        .as_ref()
        .unwrap()
        .current
        .clone();
    (result, state)
}

#[tokio::test]
async fn transition_condition_reads_the_sure_field_not_the_whole_memory() {
    // One doubtful field, one sure field: the condition reads the sure one.
    let (result, state) = dispatch_with_states(
        TRANSITION_MEMORY_SOURCE,
        "go",
        params([("note", unknown_text("n")), ("ready", sure_bool(true))]),
    )
    .await;
    assert_eq!(text_of(&result.expect("dispatch").expect("value")), "moved");
    assert_eq!(state, "busy");

    let (result, state) = dispatch_with_states(
        TRANSITION_MEMORY_SOURCE,
        "go",
        params([("note", sure_text("n")), ("ready", sure_bool(true))]),
    )
    .await;
    assert_eq!(text_of(&result.expect("dispatch").expect("value")), "moved");
    assert_eq!(state, "busy");

    // The condition's own field doubtful: the transition is refused.
    let (result, state) = dispatch_with_states(
        TRANSITION_MEMORY_SOURCE,
        "go",
        params([("note", sure_text("n")), ("ready", unknown_bool(true))]),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(state, "idle");
}

// ── winning_lines(cells) ────────────────────────────────────────────────────

const LINES_SOURCE: &str = r#"agent worker
  on result(board: Text[])
    lines = winning_lines(board)
    when lines.sure -> give "sure"
    else -> give "not-sure"

  on line(board: Text[], i: Number)
    lines = winning_lines(board)
    l = lines[i]
    when l.sure -> give "line-sure"
    else -> give "line-not-sure"

  on lines(board: Text[])
    give winning_lines(board)
"#;

fn board_with(cell: usize, value: ConfidentValue) -> ConfidentValue {
    let cells = (0..9)
        .map(|i| {
            if i == cell {
                value.clone()
            } else {
                sure_text("_")
            }
        })
        .collect();
    sure(Value::Array(cells))
}

#[tokio::test]
async fn winning_lines_takes_lowest_cell_confidence() {
    let result = dispatch_event(
        LINES_SOURCE,
        "result",
        params([("board", board_with(0, unknown_text("X")))]),
    )
    .await;
    assert_eq!(text_of(&result), "not-sure");

    let line0 = dispatch_event(
        LINES_SOURCE,
        "line",
        params([
            ("board", board_with(0, unknown_text("X"))),
            ("i", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&line0), "line-not-sure");

    // Only the line's own cells count; the outer result is unsure via line 0.
    let line1 = dispatch_event(
        LINES_SOURCE,
        "line",
        params([
            ("board", board_with(0, unknown_text("X"))),
            ("i", sure(Value::Number(1.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&line1), "line-sure");

    let unsure_result = dispatch_event(
        LINES_SOURCE,
        "result",
        params([("board", board_with(4, unsure(Value::Text("O".into()), 0.7)))]),
    )
    .await;
    assert_eq!(text_of(&unsure_result), "not-sure");
    let unsure_line = dispatch_event(
        LINES_SOURCE,
        "line",
        params([
            ("board", board_with(4, unsure(Value::Text("O".into()), 0.7))),
            ("i", sure(Value::Number(1.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&unsure_line), "line-not-sure");
    let sure_line = dispatch_event(
        LINES_SOURCE,
        "line",
        params([
            ("board", board_with(4, unsure(Value::Text("O".into()), 0.7))),
            ("i", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&sure_line), "line-sure");

    let lines = dispatch_event(
        LINES_SOURCE,
        "lines",
        params([("board", board_with(0, unknown_text("X")))]),
    )
    .await;
    assert_eq!(lines.confidence, None);
    assert_eq!(lines.source, ConfidenceSource::Unknown);
    let Value::Array(lines) = &lines.value else {
        panic!("expected Array of lines, got {:?}", lines.value);
    };
    assert_eq!(lines.len(), 8);
    assert!(lines
        .iter()
        .all(|line| matches!(&line.value, Value::Array(cells) if cells.len() == 3)));
    assert_eq!(lines[0].confidence, None);
    assert_eq!(lines[0].source, ConfidenceSource::Unknown);
    assert_eq!(lines[1].confidence, Some(1.0));
    assert_eq!(lines[1].source, ConfidenceSource::Deterministic);
    let Value::Array(first_line) = &lines[0].value else {
        panic!("expected Array, got {:?}", lines[0].value);
    };
    assert_eq!(first_line[0].confidence, None);
    assert_eq!(first_line[1].confidence, Some(1.0));
}

// ── Flow stage output used as a whole ───────────────────────────────────────

#[tokio::test]
async fn winning_lines_takes_board_confidence() {
    let cells = || (0..9).map(|_| sure_text("_")).collect::<Vec<_>>();

    // A doubtful board with sure cells: every line and the result doubt it.
    let doubtful_board = unsure(Value::Array(cells()), 0.7);
    assert_eq!(
        text_of(
            &dispatch_event(
                LINES_SOURCE,
                "result",
                params([("board", doubtful_board.clone())])
            )
            .await
        ),
        "not-sure"
    );
    assert_eq!(
        text_of(
            &dispatch_event(
                LINES_SOURCE,
                "line",
                params([
                    ("board", doubtful_board.clone()),
                    ("i", sure(Value::Number(0.0))),
                ]),
            )
            .await
        ),
        "line-not-sure"
    );
    let lines = dispatch_event(LINES_SOURCE, "lines", params([("board", doubtful_board)])).await;
    assert_eq!(lines.confidence, Some(0.7));
    assert_eq!(lines.source, ConfidenceSource::Derived(0.7));
    let Value::Array(lines) = &lines.value else {
        panic!("expected Array of lines, got {:?}", lines.value);
    };
    assert_eq!(lines.len(), 8);
    for line in lines {
        assert_eq!(line.confidence, Some(0.7));
        assert_eq!(line.source, ConfidenceSource::Derived(0.7));
    }

    // An unknown board with sure cells: every line and the result is unknown.
    let unknown_board = ConfidentValue::unknown(Value::Array(cells()));
    assert_eq!(
        text_of(
            &dispatch_event(
                LINES_SOURCE,
                "result",
                params([("board", unknown_board.clone())])
            )
            .await
        ),
        "not-sure"
    );
    let lines = dispatch_event(LINES_SOURCE, "lines", params([("board", unknown_board)])).await;
    assert_eq!(lines.confidence, None);
    assert_eq!(lines.source, ConfidenceSource::Unknown);
    let Value::Array(lines) = &lines.value else {
        panic!("expected Array of lines, got {:?}", lines.value);
    };
    for line in lines {
        assert_eq!(line.confidence, None);
        assert_eq!(line.source, ConfidenceSource::Unknown);
    }

    // A sure board with sure cells stays Deterministic.
    let sure_board = sure(Value::Array(cells()));
    let lines = dispatch_event(LINES_SOURCE, "lines", params([("board", sure_board)])).await;
    assert_eq!(lines.confidence, Some(1.0));
    assert_eq!(lines.source, ConfidenceSource::Deterministic);
    let Value::Array(lines) = &lines.value else {
        panic!("expected Array of lines, got {:?}", lines.value);
    };
    for line in lines {
        assert_eq!(line.confidence, Some(1.0));
        assert_eq!(line.source, ConfidenceSource::Deterministic);
    }
}

// ── Flow stage output used as a whole ───────────────────────────────────────

const FLOW_SOURCE: &str = r#"flow whole_flow
  needs a: Text, b: Text
  gives Text

  stage first
    x = a
    y = b

  stage second
    needs first.*
    when first.sure -> give "sure"
    else -> give "not-sure"

flow field_flow
  needs a: Text, b: Text
  gives Text

  stage first
    x = a
    y = b

  stage second
    needs first.*
    v = first.x
    when v.sure -> give "field-sure"
    else -> give "field-not-sure"

flow selected_flow
  needs a: Text, b: Text
  gives Text

  stage first
    x = a
    y = b

  stage second
    needs first.x
    when first.sure -> give "selected-sure"
    else -> give "selected-not-sure"

flow raw_flow
  needs a: Text, b: Text
  gives Text

  stage first
    x = a
    y = b

  stage second
    needs first.*
    give first

agent worker
  on run_whole(a: Text, b: Text)
    give whole_flow(a, b)

  on run_field(a: Text, b: Text)
    give field_flow(a, b)

  on run_selected(a: Text, b: Text)
    give selected_flow(a, b)

  on run_raw(a: Text, b: Text)
    give raw_flow(a, b)
"#;

#[tokio::test]
async fn flow_stage_record_takes_lowest_field_confidence() {
    let unknown_a = params([("a", unknown_text("A")), ("b", sure_text("B"))]);
    let unknown_b = params([("a", sure_text("A")), ("b", unknown_text("B"))]);
    let all_sure = params([("a", sure_text("A")), ("b", sure_text("B"))]);

    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_whole", unknown_a.clone()).await),
        "not-sure"
    );
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_whole", unknown_b.clone()).await),
        "not-sure"
    );
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_whole", all_sure.clone()).await),
        "sure"
    );

    // Reading one field keeps that field's own confidence.
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_field", unknown_a.clone()).await),
        "field-not-sure"
    );
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_field", unknown_b.clone()).await),
        "field-sure"
    );
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_field", all_sure.clone()).await),
        "field-sure"
    );

    // Only fields handed to the stage count.
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_selected", unknown_a.clone()).await),
        "selected-not-sure"
    );
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_selected", unknown_b.clone()).await),
        "selected-sure"
    );

    let raw = dispatch_event(FLOW_SOURCE, "run_raw", unknown_a).await;
    assert_eq!(raw.confidence, None);
    assert_eq!(raw.source, ConfidenceSource::Unknown);
    let Value::Record(fields) = &raw.value else {
        panic!("expected Record, got {:?}", raw.value);
    };
    assert_eq!(fields["x"].confidence, None);
    assert_eq!(fields["x"].source, ConfidenceSource::Unknown);
    assert_eq!(fields["y"].confidence, Some(1.0));
    assert_eq!(fields["y"].source, ConfidenceSource::Deterministic);

    let raw_sure = dispatch_event(FLOW_SOURCE, "run_raw", all_sure).await;
    assert_eq!(raw_sure.confidence, Some(1.0));
    assert_eq!(raw_sure.source, ConfidenceSource::Deterministic);
    let Value::Record(fields) = &raw_sure.value else {
        panic!("expected Record, got {:?}", raw_sure.value);
    };
    for field in ["x", "y"] {
        assert_eq!(fields[field].confidence, Some(1.0), "{field}");
        assert_eq!(
            fields[field].source,
            ConfidenceSource::Deterministic,
            "{field}"
        );
    }
}

// ── join() ──────────────────────────────────────────────────────────────────

const JOIN_SOURCE: &str = r#"agent worker
  on run(items: Text[], sep: Text)
    t = items.join(sep)
    when t.sure -> give "sure"
    else -> give "not-sure"

  on value(items: Text[], sep: Text)
    give items.join(sep)
"#;

#[tokio::test]
async fn join_takes_lowest_item_container_and_delimiter_confidence() {
    let items = || vec![sure_text("a"), sure_text("b")];

    for (name, list, sep, expected) in [
        (
            "unknown item",
            sure(Value::Array(vec![unknown_text("a"), sure_text("b")])),
            sure_text(","),
            "not-sure",
        ),
        (
            "unsure item",
            sure(Value::Array(vec![
                unsure(Value::Text("a".into()), 0.7),
                sure_text("b"),
            ])),
            sure_text(","),
            "not-sure",
        ),
        (
            "unsure container",
            unsure(Value::Array(items()), 0.7),
            sure_text(","),
            "not-sure",
        ),
        (
            "unsure delimiter",
            sure(Value::Array(items())),
            unsure(Value::Text(",".into()), 0.7),
            "not-sure",
        ),
        (
            "all sure",
            sure(Value::Array(items())),
            sure_text(","),
            "sure",
        ),
    ] {
        let result =
            dispatch_event(JOIN_SOURCE, "run", params([("items", list), ("sep", sep)])).await;
        assert_eq!(text_of(&result), expected, "{name}");
    }

    let value = dispatch_event(
        JOIN_SOURCE,
        "value",
        params([
            ("items", sure(Value::Array(items()))),
            ("sep", sure_text(",")),
        ]),
    )
    .await;
    assert_eq!(text_of(&value), "a,b");
    assert_eq!(value.confidence, Some(1.0));
    assert_eq!(value.source, ConfidenceSource::Deterministic);

    let unsure_item = dispatch_event(
        JOIN_SOURCE,
        "value",
        params([
            (
                "items",
                sure(Value::Array(vec![unknown_text("a"), sure_text("b")])),
            ),
            ("sep", sure_text(",")),
        ]),
    )
    .await;
    assert_eq!(text_of(&unsure_item), "a,b");
    assert_eq!(unsure_item.confidence, None);
    assert_eq!(unsure_item.source, ConfidenceSource::Unknown);
}

// ── Event record (`event`) ──────────────────────────────────────────────────

async fn run_probe(field: ConfidentValue) -> Vec<String> {
    let source = r#"event Probe
  value: Text

agent worker
  subscribe Probe
  on Probe(value: Text)
    say "placeholder"
"#;
    let mut program = forge::parser::parse(source).expect("parse should succeed");
    let say = |text: &str| {
        Stmt::Say(spanned(Expr::Template(vec![spanned(TemplatePart::Text(
            text.to_string(),
        ))])))
    };
    for item in &mut program.items {
        if let TopLevel::Agent(agent) = &mut item.node {
            let handler = &mut agent.handlers[0].node;
            handler.body = vec![spanned(Stmt::When(Box::new(WhenBlock {
                clauses: vec![spanned(WhenClause {
                    predicate: spanned(ConfidencePred {
                        subject: spanned("event".to_string()),
                        level: spanned(ConfLevel::Sure(None)),
                    }),
                    body: spanned(say("sure")),
                })],
                else_body: Some(spanned(ElseClause {
                    body: spanned(say("not-sure")),
                })),
            })))];
        }
    }
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("agent in program");
    let bus = EventBus::new_shared(None);
    let mut agent = AgentProcess::new(
        agent_decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    )
    .with_stdout_echo(false)
    .with_event_bus(bus.clone())
    .await;

    let mut fields = HashMap::new();
    fields.insert("value".to_string(), field);
    let payload = EventPayload {
        event_name: "Probe".to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields,
    };
    {
        let bus_guard = bus.read().await;
        assert_eq!(bus_guard.publish(&payload), 1, "probe must be delivered");
    }
    bus.write().await.close();
    agent.run().await.expect("agent run should succeed");
    agent.outputs()
}

#[tokio::test]
async fn event_record_takes_lowest_field_confidence() {
    assert_eq!(run_probe(unknown_text("x")).await, vec!["not-sure"]);
    assert_eq!(
        run_probe(unsure(Value::Text("x".into()), 0.7)).await,
        vec!["not-sure"]
    );
    assert_eq!(run_probe(sure_text("x")).await, vec!["sure"]);
}

// ── All-sure values keep today's confidence and source ──────────────────────

#[tokio::test]
async fn sure_values_keep_confidence_and_source() {
    let value = dispatch_event(
        INDEX_SOURCE,
        "list_value",
        params([
            ("items", text_array(vec![sure_text("a"), sure_text("b")])),
            ("idx", sure(Value::Number(0.0))),
        ]),
    )
    .await;
    assert_eq!(text_of(&value), "a");
    assert_eq!(value.confidence, Some(1.0));
    assert_eq!(value.source, ConfidenceSource::Deterministic);

    let cells = dispatch_event(MEMORY_SOURCE, "cells", params([("a", sure_text("sure"))])).await;
    assert_eq!(cells.confidence, Some(1.0));
    assert_eq!(cells.source, ConfidenceSource::Deterministic);
    let Value::Array(items) = &cells.value else {
        panic!("expected Array, got {:?}", cells.value);
    };
    assert!(items.iter().all(|item| {
        item.confidence == Some(1.0) && item.source == ConfidenceSource::Deterministic
    }));

    let board = sure(Value::Array(
        (0..9).map(|_| sure_text("_")).collect::<Vec<_>>(),
    ));
    let lines = dispatch_event(LINES_SOURCE, "lines", params([("board", board.clone())])).await;
    assert_eq!(lines.confidence, Some(1.0));
    assert_eq!(lines.source, ConfidenceSource::Deterministic);
    let Value::Array(lines) = &lines.value else {
        panic!("expected Array, got {:?}", lines.value);
    };
    for line in lines {
        assert_eq!(line.confidence, Some(1.0));
        assert_eq!(line.source, ConfidenceSource::Deterministic);
        let Value::Array(cells) = &line.value else {
            panic!("expected Array, got {:?}", line.value);
        };
        assert!(cells.iter().all(|cell| {
            cell.confidence == Some(1.0) && cell.source == ConfidenceSource::Deterministic
        }));
    }
    assert_eq!(
        text_of(&dispatch_event(LINES_SOURCE, "result", params([("board", board.clone())])).await),
        "sure"
    );
    assert_eq!(
        text_of(
            &dispatch_event(
                LINES_SOURCE,
                "line",
                params([("board", board), ("i", sure(Value::Number(0.0)))]),
            )
            .await
        ),
        "line-sure"
    );

    let all_sure = || params([("a", sure_text("A")), ("b", sure_text("B"))]);
    let raw = dispatch_event(FLOW_SOURCE, "run_raw", all_sure()).await;
    assert_eq!(raw.confidence, Some(1.0));
    assert_eq!(raw.source, ConfidenceSource::Deterministic);
    let Value::Record(fields) = &raw.value else {
        panic!("expected Record, got {:?}", raw.value);
    };
    for field in ["x", "y"] {
        assert_eq!(fields[field].confidence, Some(1.0), "{field}");
        assert_eq!(
            fields[field].source,
            ConfidenceSource::Deterministic,
            "{field}"
        );
    }
    assert_eq!(
        text_of(&dispatch_event(FLOW_SOURCE, "run_whole", all_sure()).await),
        "sure"
    );

    let joined = dispatch_event(
        JOIN_SOURCE,
        "value",
        params([
            (
                "items",
                sure(Value::Array(vec![sure_text("a"), sure_text("b")])),
            ),
            ("sep", sure_text(",")),
        ]),
    )
    .await;
    assert_eq!(text_of(&joined), "a,b");
    assert_eq!(joined.confidence, Some(1.0));
    assert_eq!(joined.source, ConfidenceSource::Deterministic);

    let mut claim_fields = HashMap::new();
    claim_fields.insert("tests_run".to_string(), sure(Value::Number(5.0)));
    claim_fields.insert("tests_passed".to_string(), sure(Value::Number(5.0)));
    let claims = extract_implicit_claims(&claim_fields);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].kind, ClaimKind::TestsPass);
    assert_eq!(claims[0].confidence, Some(1.0));
    assert_eq!(claims[0].source, ConfidenceSource::Deterministic);

    assert_eq!(run_probe(sure_text("x")).await, vec!["sure"]);
}
