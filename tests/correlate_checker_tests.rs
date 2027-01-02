// FORGE correlate checker tests — issue #334
// Covers each CheckError variant plus the canonical green path.

use forge::checker::{check_all, correlate_checker};
use forge::diagnostic::{Diagnostic, DiagnosticKind};
use forge::parser::parse;

fn check(source: &str) -> Vec<Diagnostic> {
    let program = parse(source).expect("parse must succeed");
    correlate_checker::check(&program, "test.forge")
}

fn check_all_diags(source: &str) -> Vec<Diagnostic> {
    let program = parse(source).expect("parse must succeed");
    check_all(&program, "test.forge")
}

fn errors(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags
        .iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Error))
        .collect()
}

// ── Green path ────────────────────────────────────────────────────────────────

#[test]
fn canonical_slack_specialist_is_clean() {
    let source = "\
event SlackMention
  thread_ts: Text
  message: Text
event SlackReply
  thread_ts: Text
agent slack_specialist
  memory persistent
    thread_ts: Text
    task_id: Text
  correlate on SlackMention.thread_ts
    mode: wake
    emit: SlackReply
  on SlackReply
    say \"handled\"
";
    let diags = check(source);
    assert!(
        errors(&diags).is_empty(),
        "expected no errors, got: {:#?}",
        diags
    );
}

#[test]
fn canonical_slack_specialist_with_inline_handler_is_clean() {
    // `mode: wake` can drop `emit:` when the agent already handles the event directly.
    let source = "\
event SlackMention
  thread_ts: Text
agent slack_specialist
  memory persistent
    thread_ts: Text
  correlate on SlackMention.thread_ts
    mode: wake
  on SlackMention
    say \"handled\"
";
    let diags = check(source);
    assert!(errors(&diags).is_empty(), "got: {:#?}", diags);
}

// ── Unknown event / field ──────────────────────────────────────────────────────

#[test]
fn correlate_on_unknown_event_is_flagged() {
    let source = "\
event Out
  thread_ts: Text
agent a
  memory persistent
    thread_ts: Text
  correlate on NotDeclared.thread_ts
    mode: wake
    emit: Out
  on Out
    say \"ok\"
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("unknown event")),
        "expected unknown-event error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_on_unknown_field_is_flagged() {
    let source = "\
event E
  other: Text
agent a
  memory persistent
    thread_ts: Text
  correlate on E.thread_ts
    mode: wake
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("no field")),
        "expected missing-field error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_on_non_text_field_is_flagged() {
    let source = "\
event E
  n: Number
agent a
  memory persistent
    n: Text
  correlate on E.n
    mode: wake
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("must be `Text`")),
        "expected field-not-Text error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_non_text_array_types_are_reported_in_source_form() {
    for (declared, shown) in [("Text[]", "Text[]"), ("Text[3]", "Text[3]")] {
        let source = format!(
            "\
event E
  n: {declared}
agent a
  memory persistent
    n: Text
  correlate on E.n
    mode: wake
  on E
    say \"ok\"
"
        );
        let diags = check_all_diags(&source);
        let errs = errors(&diags);
        let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E132"], "{declared}: {diags:#?}");
        assert!(
            errs[0].message.contains(&format!("is `{shown}`")),
            "{declared}: {:?}",
            errs[0]
        );
        assert!(
            !errs[0].message.contains("Array"),
            "{declared}: {:?}",
            errs[0]
        );
    }
}

// ── Memory-field requirement ───────────────────────────────────────────────────

#[test]
fn correlate_without_matching_memory_field_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory persistent
    other: Text
  correlate on E.k
    mode: wake
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("memory persistent")),
        "expected missing-memory-field error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_without_memory_persistent_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory
    k: Text
  correlate on E.k
    mode: wake
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("memory persistent")),
        "expected missing-memory-field error when memory is non-persistent, got: {:#?}",
        diags
    );
}

// ── Mode / emit coherence ──────────────────────────────────────────────────────

#[test]
fn correlate_missing_mode_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory persistent
    k: Text
  correlate on E.k
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("missing a `mode:`")),
        "expected missing-mode error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_wake_without_emit_or_handler_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory persistent
    k: Text
  correlate on E.k
    mode: wake
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("no `emit:`")),
        "expected wake-missing-pair error, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_without_emit_or_handler_is_e135_for_wake_and_spawn() {
    for mode in ["wake", "spawn"] {
        let source = format!(
            "\
event E
  k: Text
agent a
  memory persistent
    k: Text
  correlate on E.k
    mode: {mode}
  on start
    say \"ok\"
"
        );
        let diags = check_all_diags(&source);
        let errs = errors(&diags);
        let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E135"], "{mode}: {diags:#?}");
        assert_eq!(
            &source[errs[0].span.start..errs[0].span.end],
            format!("mode: {mode}"),
            "{mode}"
        );
        assert!(
            errs[0].message.contains("no `emit:`") && errs[0].message.contains("no `on E` handler"),
            "{mode}: {:?}",
            errs[0]
        );
        assert!(
            errs[0]
                .help
                .as_deref()
                .is_some_and(|h| h.contains("emit: SomeEvent") && h.contains("on E")),
            "{mode}: {:?}",
            errs[0]
        );
    }
}

// ── Emitted event checks (#781) ───────────────────────────────────────────────

#[test]
fn emitted_event_field_subset_of_inbound_event_is_clean() {
    let source = "\
event Inbound
  id: Text
  extra: Number
event Reply
  id: Text
agent worker
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: wake
    emit: Reply
  on Reply
    say \"ok\"
";
    let diags = check_all_diags(source);
    assert!(
        errors(&diags).is_empty(),
        "expected no errors, got: {:#?}",
        diags
    );
}

#[test]
fn correlate_emits_unknown_event_is_e138_at_emit_name() {
    let source = "\
event Inbound
  id: Text
agent worker
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: wake
    emit: Missing
  on start
    say \"ok\"
";
    let diags = check_all_diags(source);
    let errs = errors(&diags);
    let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
    assert_eq!(codes, vec!["E138"], "{diags:#?}");
    assert_eq!(&source[errs[0].span.start..errs[0].span.end], "Missing");
    assert!(errs[0].message.contains("Missing"), "{:?}", errs[0]);
}

#[test]
fn correlate_emit_of_reserved_event_reports_only_e166() {
    let source = "\
event Inbound
  id: Text
agent worker
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: wake
    emit: WardenRestarted
  on start
    say \"ok\"
";
    let diags = check_all_diags(source);
    let errs = errors(&diags);
    let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
    assert_eq!(codes, vec!["E166"], "{diags:#?}");
    assert_eq!(
        &source[errs[0].span.start..errs[0].span.end],
        "WardenRestarted"
    );
}

#[test]
fn correlate_emitted_event_without_handler_is_e135_for_wake_and_spawn() {
    for mode in ["wake", "spawn"] {
        let source = format!(
            "\
event Inbound
  id: Text
event Reply
  id: Text
agent worker
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: {mode}
    emit: Reply
  on start
    say \"ok\"
"
        );
        let diags = check_all_diags(&source);
        let errs = errors(&diags);
        let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E135"], "{mode}: {diags:#?}");
        assert_eq!(&source[errs[0].span.start..errs[0].span.end], "Reply");
        assert!(
            errs[0].message.contains("on Reply"),
            "{mode}: {:?}",
            errs[0]
        );
        assert!(
            errs[0]
                .help
                .as_deref()
                .is_some_and(|h| h.contains("on Reply")),
            "{mode}: {:?}",
            errs[0]
        );
    }
}

#[test]
fn correlate_emitted_event_fields_missing_or_wrong_type_are_e139_each() {
    let source = "\
event Inbound
  id: Text
  count: Number
event Reply
  id: Text
  count: Text
  extra: Text
agent worker
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: wake
    emit: Reply
  on Reply
    say \"ok\"
";
    let diags = check_all_diags(source);
    let errs = errors(&diags);
    let codes: Vec<&str> = errs.iter().map(|d| d.code).collect();
    assert_eq!(codes, vec!["E139", "E139"], "{diags:#?}");
    for err in &errs {
        assert_eq!(&source[err.span.start..err.span.end], "Reply");
        assert!(err.message.contains("Inbound"), "{:?}", err);
        assert!(err.message.contains("Reply"), "{:?}", err);
    }
    assert!(errs[0].message.contains("count"), "{:?}", errs[0]);
    assert!(errs[0].message.contains("Number"), "{:?}", errs[0]);
    assert!(errs[0].message.contains("Text"), "{:?}", errs[0]);
    assert!(errs[1].message.contains("extra"), "{:?}", errs[1]);
}

// ── Duplicates ────────────────────────────────────────────────────────────────

#[test]
fn duplicate_correlate_pair_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory persistent
    k: Text
  correlate on E.k
    mode: wake
    emit: Out
  correlate on E.k
    mode: wake
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter()
            .any(|d| d.message.contains("duplicate correlate")),
        "expected duplicate-correlate error, got: {:#?}",
        diags
    );
}

#[test]
fn duplicate_option_is_flagged() {
    let source = "\
event E
  k: Text
agent a
  memory persistent
    k: Text
  correlate on E.k
    mode: wake
    mode: spawn
    emit: Out
  on start
    say \"ok\"
";
    let diags = check(source);
    let errs = errors(&diags);
    assert!(
        errs.iter().any(|d| d.message.contains("duplicate `mode`")),
        "expected duplicate-option error, got: {:#?}",
        diags
    );
}
