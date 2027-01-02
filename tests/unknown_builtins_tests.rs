// Issue #885: unknown built-in namespace members, methods and properties are
// E173 in `forge check` and runtime errors that name the whole call. The
// checker and runtime read one table (`forge::builtins`); these tests fail if
// a name known to one side is unknown to the other.

use std::path::Path;
use std::sync::Arc;

use forge::builtins::{self, ReceiverKind};
use forge::checker::{check_all, resolution_checker};
use forge::diagnostic::Diagnostic;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::parser::parse;
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::session_manager::SessionManager;

// ── Helpers ──────────────────────────────────────────────────────

fn parse_ok(src: &str) -> forge::ast::Program {
    parse(src).unwrap_or_else(|e| panic!("parse failed for:\n{src}\n{e:?}"))
}

fn diags(src: &str) -> Vec<Diagnostic> {
    resolution_checker::check(&parse_ok(src), "test.forge")
}

fn e173(src: &str) -> Vec<Diagnostic> {
    diags(src)
        .into_iter()
        .filter(|d| d.code == "E173")
        .collect()
}

fn main_with(expr: &str) -> String {
    format!("fn main\n  {expr}\n")
}

fn forge_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

async fn run_program(src: &str, dir: &Path) -> (Option<RuntimeError>, Vec<String>) {
    let program = parse_ok(src);
    let mock = MockProvider::new("mock").with_default("mock response");
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", Arc::new(mock));
    let executor = TaskExecutor::new(program, Arc::new(registry), None)
        .with_working_dir(dir.to_path_buf())
        .with_session_manager(Arc::new(SessionManager::new(dir.join("sessions"))));
    let result = executor.run().await;
    let outputs = executor.outputs();
    (result.err(), outputs)
}

async fn run_once(src: &str) -> (Option<RuntimeError>, Vec<String>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    run_program(src, tmp.path()).await
}

async fn runtime_error(src: &str) -> RuntimeError {
    let (err, _) = run_once(src).await;
    err.unwrap_or_else(|| panic!("expected a runtime error for:\n{src}"))
}

fn assert_not_unknown(err: &RuntimeError, what: &str) {
    assert!(
        !matches!(
            err,
            RuntimeError::UnknownFunction { .. } | RuntimeError::UnknownMethod { .. }
        ),
        "{what} was reported as an unknown built-in: {err:?}"
    );
}

// ── Checker: issue examples ──────────────────────────────────────

#[test]
fn issue_examples_are_e173_with_usable_help() {
    let cases: &[(&str, &str, Option<&str>)] = &[
        (
            "fn main\n  t = \"Ab\"\n  say text.length(t)\n",
            "unknown function `text.length`",
            Some("use `t.length`"),
        ),
        (
            "fn main\n  t = \"Ab\"\n  say text.lower(t)\n",
            "unknown function `text.lower`",
            Some("use `t.lower()`"),
        ),
        (
            "fn main\n  t = \"Ab\"\n  say text.trim(t)\n",
            "unknown function `text.trim`",
            Some("use `t.trim()`"),
        ),
        (
            "fn main\n  say knowledge.nonsense(\"a\")\n",
            "unknown function `knowledge.nonsense`",
            None,
        ),
        (
            "fn main\n  say data.nonsense(\"a\")\n",
            "unknown function `data.nonsense`",
            None,
        ),
        (
            "fn main\n  t = \"Ab\"\n  say t.nonsense()\n",
            "unknown method `t.nonsense()` on Text",
            None,
        ),
        (
            "fn main\n  t = \"Ab\"\n  say t.to_lower()\n",
            "unknown method `t.to_lower()` on Text",
            None,
        ),
    ];
    for (src, message, help) in cases {
        let ds = e173(src);
        assert_eq!(ds.len(), 1, "expected one E173 for:\n{src}\n{ds:?}");
        assert_eq!(ds[0].message, *message, "{ds:?}");
        if let Some(help) = help {
            assert_eq!(ds[0].help.as_deref(), Some(*help), "{ds:?}");
        }
    }

    let knowledge = &e173("fn main\n  say knowledge.nonsense(\"a\")\n")[0];
    let knowledge_help = knowledge.help.as_deref().unwrap_or_default();
    assert!(
        knowledge_help.contains("closest member is `knowledge.open`"),
        "{knowledge_help}"
    );
    assert!(
        knowledge_help.contains("query, list, open, supersede"),
        "{knowledge_help}"
    );

    let data = &e173("fn main\n  say data.nonsense(\"a\")\n")[0];
    let data_help = data.help.as_deref().unwrap_or_default();
    assert!(
        data_help.contains("closest member is `data.delete`"),
        "{data_help}"
    );
    assert!(
        data_help.contains("store, get, list, delete, embed, search"),
        "{data_help}"
    );

    let to_lower = &e173("fn main\n  t = \"Ab\"\n  say t.to_lower()\n")[0];
    let to_lower_help = to_lower.help.as_deref().unwrap_or_default();
    assert!(
        to_lower_help.contains("`t.lower()`"),
        "to_lower help must give the close method form: {to_lower_help}"
    );

    let method = &e173("fn main\n  t = \"Ab\"\n  say t.nonsense()\n")[0];
    let method_help = method.help.as_deref().unwrap_or_default();
    assert!(
        method_help.contains("lower()") && method_help.contains("trim()"),
        "method help must list methods that exist: {method_help}"
    );

    // `check_all` includes the resolution pass that emits E173.
    let src = "fn main\n  t = \"Ab\"\n  say text.length(t)\n";
    let all = check_all(&parse_ok(src), "test.forge");
    assert!(
        all.iter()
            .any(|d| d.code == "E173" && d.message.contains("text.length")),
        "{all:?}"
    );
}

#[test]
fn known_and_unknown_types_are_checked_conservatively() {
    // Declared record fields are known; methods apply to their field type.
    assert!(e173(
        "type Note\n  title: Text\n\nfn main\n  note = Note(title: \"X\")\n  say note.title\n  say note.title.lower()\n  say note.title.length\n"
    )
    .is_empty());

    let bad = e173(
        "type Note\n  title: Text\n\nfn main\n  note = Note(title: \"X\")\n  say note.bogus\n",
    );
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].message, "unknown property `note.bogus` on Note");
    assert!(
        bad[0].help.as_deref().is_some_and(|h| h.contains("title")),
        "{bad:?}"
    );

    // A record is a known type: Text-only methods are rejected on it.
    let bad = e173(
        "type Note\n  title: Text\n\nfn main\n  note = Note(title: \"X\")\n  say note.lower()\n",
    );
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].message, "unknown method `note.lower()` on Note");

    // Known Number: no Text properties.
    let bad = e173("fn main\n  n = 1\n  say n.lower\n  say n.len()\n");
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert_eq!(bad[0].message, "unknown property `n.lower` on Number");
    assert_eq!(bad[1].message, "unknown method `n.len()` on Number");

    // Event fields are typed like declared parameters.
    let bad =
        e173("event Ping\n  n: Number\n\nagent a\n  on Ping\n    say n.lower()\n    say n.lower\n");
    assert!(
        bad.iter().all(|d| d.message.ends_with("on Number")),
        "{bad:?}"
    );
    assert_eq!(bad.len(), 2, "{bad:?}");

    // Unknown type: a name that exists on some value is not rejected...
    assert!(e173(
        "task fetch\n  do\n    say \"x\"\n\nfn main\n  x = fetch()\n  say x.status\n  say x.status()\n  say x.lower()\n  say x.lower\n  say x.length\n"
    )
    .is_empty());
    // ...but a name no value has is.
    let bad = e173(
        "task fetch\n  do\n    say \"x\"\n\nfn main\n  x = fetch()\n  say x.nonsense()\n  say x.nonsense\n",
    );
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(
        bad[0].message.starts_with("unknown method `x.nonsense()`"),
        "{bad:?}"
    );
    assert!(
        bad[1].message.starts_with("unknown property `x.nonsense`"),
        "{bad:?}"
    );
}

#[test]
fn flow_stage_bindings_and_unknown_type_names_are_accepted() {
    assert!(e173(
        "flow f\n  needs seed: Text\n\n  stage first\n    draft = seed\n\n  stage second\n    needs first.draft\n    say first.draft\n    give first.draft\n"
    )
    .is_empty());

    // Every runtime record field is a name some value has.
    let mut src = String::from("task fetch\n  do\n    say \"x\"\n\nfn main\n  x = fetch()\n");
    for field in builtins::RUNTIME_RECORD_FIELDS {
        src.push_str(&format!("  say x.{field}\n"));
    }
    let ds = e173(&src);
    assert!(ds.is_empty(), "runtime record fields rejected: {ds:?}");

    // Every value method and property exists on some type.
    for spec in builtins::VALUE_METHODS {
        let src = format!(
            "task fetch\n  do\n    say \"x\"\n\nfn main\n  x = fetch()\n  say x.{}()\n",
            spec.name
        );
        assert!(
            e173(&src).is_empty(),
            "value method {} rejected on unknown type",
            spec.name
        );
    }
    for spec in builtins::VALUE_PROPERTIES {
        let src = format!(
            "task fetch\n  do\n    say \"x\"\n\nfn main\n  x = fetch()\n  say x.{}\n",
            spec.name
        );
        assert!(
            e173(&src).is_empty(),
            "value property {} rejected on unknown type",
            spec.name
        );
    }
}

#[test]
fn local_names_shadowing_namespaces_keep_their_meaning() {
    // An existing namespace member wins over a local or parameter with the
    // namespace's name: `needs text: Text` with `text.to_number(text, 0)` is
    // still the built-in. Every namespace is exercised with a same-named
    // parameter unless the grammar reserves the name as a keyword.
    let tmp = tempfile::tempdir().expect("tempdir");
    for spec in builtins::NAMESPACES {
        match spec.name {
            "command" | "session" => {
                // `command` and `session` are grammar keywords: a parameter
                // cannot use them, so only their members without a local
                // parameter are checked here.
                assert!(
                    parse(&format!(
                        "task probe\n  needs {}: Text\n  do\n    say \"x\"\n",
                        spec.name
                    ))
                    .is_err(),
                    "{} must be a grammar keyword",
                    spec.name
                );
                for member in spec.members {
                    let src = main_with(&format!("say {}.{}(\"h\")", spec.name, member));
                    let ds = e173(&src);
                    assert!(ds.is_empty(), "{}.{}: {ds:?}", spec.name, member);
                }
            }
            "llm" => {
                // `llm` members are language forms, not method calls; method
                // syntax stays a parse error even when a local `llm` exists.
                for member in spec.members {
                    let method = format!(
                        "task probe\n  needs llm: Text\n  do\n    say llm.{member}(\"x\")\n\nfn main\n  probe(\"local\")\n"
                    );
                    assert!(
                        parse(&method).is_err(),
                        "llm.{member} must not parse as a method call"
                    );
                    let canonical = match *member {
                        "reason" => "task probe\n  needs llm: Text\n  do\n    say reason \"x\"\n\nfn main\n  probe(\"local\")\n",
                        "classify" => "task probe\n  needs llm: Text\n  do\n    say classify \"x\" into [\"a\"]\n\nfn main\n  probe(\"local\")\n",
                        other => panic!("no canonical form for llm.{other}"),
                    };
                    let ds = e173(canonical);
                    assert!(ds.is_empty(), "llm.{member} with local llm: {ds:?}");
                }
                // An unknown member falls back to the local value.
                let bad = e173(
                    "task probe\n  needs llm: Text\n  do\n    say llm.nonsense()\n\nfn main\n  probe(\"local\")\n",
                );
                assert_eq!(bad.len(), 1, "{bad:?}");
                assert_eq!(bad[0].message, "unknown method `llm.nonsense()` on Text");
            }
            "skill" => {
                // `skill` members are dynamic (manifest-resolved); a local
                // `skill` does not hide `skill.<namespace>.<method>()`.
                let src = "task probe\n  needs skill: Text\n  do\n    say skill.demo.run()\n\nfn main\n  probe(\"local\")\n";
                let ds = e173(src);
                assert!(ds.is_empty(), "skill.demo.run with local skill: {ds:?}");
                // A name that is not a skill call uses the local value.
                let src = "task probe\n  needs skill: Text\n  do\n    say skill.lower()\n\nfn main\n  probe(\"local\")\n";
                let ds = e173(src);
                assert!(ds.is_empty(), "skill.lower with local skill: {ds:?}");
            }
            _ => {
                for member in spec.members {
                    let expr = namespace_probe(spec.name, member, tmp.path());
                    let src = format!(
                        "task probe\n  needs {ns}: Text\n  do\n    say {expr}\n\nfn main\n  probe(\"local\")\n",
                        ns = spec.name
                    );
                    let ds = e173(&src);
                    assert!(
                        ds.is_empty(),
                        "local {} hides built-in {}.{}: {ds:?}\n{src}",
                        spec.name,
                        spec.name,
                        member
                    );
                }
            }
        }
    }

    // A name the namespace does not have uses the local value's method or
    // property.
    for src in [
        "fn main\n  text = \"Ab\"\n  say text.lower()\n  say text.length\n",
        "fn main\n  data = \"a,b\"\n  say data.split(\",\").length\n",
        "fn main\n  knowledge = \"fact\"\n  say knowledge.length\n",
        "fn main\n  web = \" hi \"\n  say web.trim()\n",
        "fn main\n  env = \"Ab\"\n  say env.lower()\n  say env.length\n",
        "fn main\n  proc = \"Ab\"\n  say proc.lower()\n  say proc.length\n",
    ] {
        let ds = e173(src);
        assert!(ds.is_empty(), "shadowing rejected:\n{src}\n{ds:?}");
    }

    // If neither the namespace nor the local value has the name, it is E173.
    let bad = e173("fn main\n  text = \"Ab\"\n  say text.nonsense()\n");
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].message, "unknown method `text.nonsense()` on Text");

    // A member call on a namespace-named local has the built-in's result
    // type, so the chain reports the same E173 with or without the local.
    let with_local =
        e173("task probe\n  needs text: Text\n  do\n    say text.to_number(text, 0).lower()\n");
    let without_local = e173("fn main\n  say text.to_number(\"41\", 0).lower()\n");
    assert_eq!(with_local.len(), 1, "{with_local:?}");
    assert_eq!(without_local.len(), 1, "{without_local:?}");
    assert_eq!(with_local[0].message, without_local[0].message);
    assert!(
        with_local[0].message.ends_with("on Number"),
        "{with_local:?}"
    );
}

#[test]
fn pool_only_accepts_send() {
    let src = "agent w\n  on start\n    say \"x\"\n\npool team\n  workers: w * 1\n  strategy: all\n\nfn main\n  say team.send(\"e\", \"p\")\n";
    assert!(e173(src).is_empty());

    let src = "agent w\n  on start\n    say \"x\"\n\npool team\n  workers: w * 1\n  strategy: all\n\nfn main\n  say team.cast()\n";
    let bad = e173(src);
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].message, "unknown method `team.cast()`");
    assert_eq!(bad[0].help.as_deref(), Some("use `team.send(...)`"));
}

#[test]
fn agent_result_metadata_fields_are_dynamic() {
    let src = "task fetch\n  gives AgentResult\n  do\n    give AgentResult(plan: \"x\", confidence: 0.5)\n\nfn main\n  result = fetch()\n  say result.metadata.tokens_in\n  say result.metadata.verification.status\n";
    let ds = e173(src);
    assert!(ds.is_empty(), "agent result metadata rejected: {ds:?}");
}

#[test]
fn explain_e173_covers_unknown_builtins() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["explain", "E173"])
        .output()
        .expect("failed to execute forge binary");
    assert!(
        output.status.success(),
        "forge explain E173 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "E173",
        "unknown function",
        "unknown method",
        "text.length",
        "t.length",
        "t.lower()",
        "Wrong:",
        "Right:",
        "skill",
    ] {
        assert!(
            stdout.contains(needle),
            "explain E173 must mention {needle}: {stdout}"
        );
    }

    let info = forge::diagnostic_codes::lookup("E173").expect("E173 registered");
    let wrong_marker = "Wrong:\n";
    let right_marker = "\n\nRight:\n";
    let wrong_start = info.explain.find(wrong_marker).expect("Wrong:") + wrong_marker.len();
    let right_rel = info.explain[wrong_start..]
        .find(right_marker)
        .expect("Right:");
    let wrong = format!("{}\n", &info.explain[wrong_start..wrong_start + right_rel]);
    let right = format!(
        "{}\n",
        &info.explain[wrong_start + right_rel + right_marker.len()..]
    );

    let wrong_diags = check_all(&parse_ok(&wrong), "wrong.forge");
    let codes: Vec<&str> = wrong_diags
        .iter()
        .filter(|d| matches!(d.kind, forge::diagnostic::DiagnosticKind::Error))
        .map(|d| d.code)
        .collect();
    assert_eq!(codes, vec!["E173"], "Wrong snippet: {wrong_diags:?}");

    let right_diags = check_all(&parse_ok(&right), "right.forge");
    assert!(
        right_diags.is_empty(),
        "Right snippet must check clean: {right_diags:?}"
    );
}

#[test]
fn explain_e172_keeps_build_skill_refusal() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["explain", "E172"])
        .output()
        .expect("failed to execute forge binary");
    assert!(
        output.status.success(),
        "forge explain E172 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for needle in ["E172", "skill", "forge build", "Wrong:", "Right:"] {
        assert!(
            stdout.contains(needle),
            "explain E172 must mention {needle}: {stdout}"
        );
    }
}

// ── Runtime: issue examples and shadowing ────────────────────────

#[tokio::test]
async fn runtime_unknown_calls_name_the_whole_call() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "fn main\n  t = \"Ab\"\n  say text.length(t)\n",
            "text.length",
            "unknown function `text.length`",
        ),
        (
            "fn main\n  t = \"Ab\"\n  say text.lower(t)\n",
            "text.lower",
            "unknown function `text.lower`",
        ),
        (
            "fn main\n  say knowledge.nonsense(\"a\")\n",
            "knowledge.nonsense",
            "unknown function `knowledge.nonsense`",
        ),
        (
            "fn main\n  say data.nonsense(\"a\")\n",
            "data.nonsense",
            "unknown function `data.nonsense`",
        ),
        (
            "fn main\n  say command.nonsense()\n",
            "command.nonsense",
            "unknown function `command.nonsense`",
        ),
        (
            "fn main\n  say session.nonsense()\n",
            "session.nonsense",
            "unknown function `session.nonsense`",
        ),
        (
            "fn main\n  say llm.nonsense(\"x\")\n",
            "llm.nonsense",
            "unknown function `llm.nonsense`",
        ),
        (
            "fn main\n  say web.nonsense(\"x\")\n",
            "web.nonsense",
            "unknown function `web.nonsense`",
        ),
    ];
    for (src, name, display) in cases {
        let err = runtime_error(src).await;
        match &err {
            RuntimeError::UnknownFunction { name: got } => assert_eq!(got, name, "{src}"),
            other => panic!("expected UnknownFunction `{name}`, got {other:?} for:\n{src}"),
        }
        assert_eq!(err.to_string(), *display, "for:\n{src}");
    }

    let cases: &[(&str, &str, &str)] = &[
        (
            "fn main\n  t = \"Ab\"\n  say t.nonsense()\n",
            "t.nonsense()",
            "unknown method `t.nonsense()`",
        ),
        (
            "fn main\n  t = \"Ab\"\n  say t.to_lower()\n",
            "t.to_lower()",
            "unknown method `t.to_lower()`",
        ),
    ];
    for (src, name, display) in cases {
        let err = runtime_error(src).await;
        match &err {
            RuntimeError::UnknownMethod { name: got } => assert_eq!(got, name, "{src}"),
            other => panic!("expected UnknownMethod `{name}`, got {other:?} for:\n{src}"),
        }
        assert_eq!(err.to_string(), *display, "for:\n{src}");
    }
}

#[tokio::test]
async fn runtime_shadowing_keeps_the_local_meaning() {
    // An existing namespace member wins over a local or parameter with the
    // namespace's name, matching development behavior.
    let tmp = tempfile::tempdir().expect("tempdir");
    for spec in builtins::NAMESPACES {
        match spec.name {
            "command" | "session" => {
                // Grammar keywords cannot be parameter names; run their
                // members without a local parameter.
                for member in spec.members {
                    let src = main_with(&format!("say {}.{}(\"h\")", spec.name, member));
                    let ds = e173(&src);
                    assert!(ds.is_empty(), "{}.{}: {ds:?}", spec.name, member);
                    if spec.name == "command" {
                        let (err, _) = run_program(&src, tmp.path()).await;
                        let err = err.unwrap_or_else(|| {
                            panic!("{}.{}: expected an error", spec.name, member)
                        });
                        assert_not_unknown(&err, &format!("{}.{}", spec.name, member));
                        assert!(
                            matches!(err, RuntimeError::Unsupported(ref msg) if msg.contains("command manager")),
                            "{}.{}: {err:?}",
                            spec.name,
                            member
                        );
                    } else {
                        let (err, outputs) = run_program(&src, tmp.path()).await;
                        assert!(err.is_none(), "{}.{}: {err:?}", spec.name, member);
                        assert_eq!(outputs, vec!["unknown session: h"]);
                    }
                }
            }
            "llm" => {
                for (member, form) in [
                    ("reason", "reason \"x\""),
                    ("classify", "classify \"x\" into [\"a\"]"),
                ] {
                    let src = format!(
                        "task probe\n  needs llm: Text\n  do\n    say {form}\n\nfn main\n  probe(\"local\")\n"
                    );
                    let ds = e173(&src);
                    assert!(ds.is_empty(), "llm.{member}: {ds:?}");
                    let (err, outputs) = run_program(&src, tmp.path()).await;
                    assert!(err.is_none(), "llm.{member}: {err:?}");
                    assert_eq!(outputs, vec!["mock response"], "llm.{member}");
                }
            }
            "skill" => {
                let src = "task probe\n  needs skill: Text\n  do\n    say skill.demo.run()\n\nfn main\n  probe(\"local\")\n";
                let ds = e173(src);
                assert!(ds.is_empty(), "skill.demo.run: {ds:?}");
                let (err, _) = run_program(src, tmp.path()).await;
                let err = err.expect("skill call without an executor must fail");
                assert_not_unknown(&err, "skill.demo.run()");
                assert!(
                    matches!(err, RuntimeError::Unsupported(ref msg) if msg.contains("skill executor")),
                    "{err:?}"
                );
                let src = "task probe\n  needs skill: Text\n  do\n    say skill.lower()\n\nfn main\n  probe(\"local\")\n";
                let (err, outputs) = run_program(src, tmp.path()).await;
                assert!(err.is_none(), "{err:?}");
                assert_eq!(outputs, vec!["local"]);
            }
            _ => {
                for member in spec.members {
                    let expr = namespace_probe(spec.name, member, tmp.path());
                    let src = format!(
                        "task probe\n  needs {ns}: Text\n  do\n    say {expr}\n\nfn main\n  probe(\"local\")\n",
                        ns = spec.name
                    );
                    let ds = e173(&src);
                    assert!(
                        ds.is_empty(),
                        "local {} hides built-in {}.{}: {ds:?}",
                        spec.name,
                        spec.name,
                        member
                    );
                    let (err, outputs) = run_program(&src, tmp.path()).await;
                    if let Some(err) = &err {
                        assert_not_unknown(err, &format!("{}.{}", spec.name, member));
                    }
                    match (spec.name, *member) {
                        ("data", "store" | "delete") => {
                            assert!(err.is_none(), "{}.{}: {err:?}", spec.name, member);
                            assert_eq!(outputs, vec!["()"]);
                        }
                        ("data", "get") | ("knowledge", "query") => {
                            assert!(err.is_none(), "{}.{}: {err:?}", spec.name, member);
                            assert_eq!(outputs, vec![""]);
                        }
                        ("data", "list") | ("knowledge", "list") => {
                            assert!(err.is_none(), "{}.{}: {err:?}", spec.name, member);
                            assert_eq!(outputs, vec!["[]"]);
                        }
                        ("data", "embed" | "search") => {
                            let err = err.expect("embeddings config is required");
                            assert!(
                                matches!(err, RuntimeError::Unsupported(ref msg) if msg.contains("embeddings")),
                                "{err:?}"
                            );
                        }
                        ("env", "get") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(outputs, vec!["fallback"]);
                        }
                        ("file", "write") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(outputs, vec!["ok"]);
                        }
                        ("file", "read") => {
                            assert!(err.is_none(), "{err:?}");
                            assert!(
                                outputs.len() == 1
                                    && outputs[0].contains("file.read")
                                    && outputs[0].contains("(os error 2)"),
                                "{outputs:?}"
                            );
                        }
                        ("json" | "toml", "parse") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(
                                outputs,
                                vec![format!("{}.parse: unknown type 'Note'", spec.name)]
                            );
                        }
                        ("knowledge", "open") => {
                            let err = err.expect("unknown knowledge id must fail");
                            assert!(
                                matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("unknown id")),
                                "{err:?}"
                            );
                        }
                        ("knowledge", "supersede") => {
                            let err = err.expect("missing knowledge store must fail");
                            assert!(
                                matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("no knowledge store")),
                                "{err:?}"
                            );
                        }
                        ("proc", "exit") => {
                            assert!(matches!(err, Some(RuntimeError::Exit(0))), "{err:?}");
                        }
                        ("text", "to_number") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(outputs, vec!["12"]);
                        }
                        ("text", "replace") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(outputs, vec!["zbc"]);
                        }
                        ("text", "short_id") => {
                            assert!(err.is_none(), "{err:?}");
                            assert_eq!(outputs.len(), 1);
                            assert_eq!(outputs[0].len(), 8, "{outputs:?}");
                            assert!(
                                outputs[0].chars().all(|c| c.is_ascii_hexdigit()),
                                "{outputs:?}"
                            );
                        }
                        ("web", "fetch" | "post") => {
                            let err = err.expect("invalid URL must fail");
                            assert!(
                                matches!(err, RuntimeError::FlowError(ref msg) if msg.contains("HTTP error")),
                                "{err:?}"
                            );
                        }
                        other => panic!("unchecked namespace member {other:?}"),
                    }
                }
            }
        }
    }

    // The issue example: a parameter named `text` with an existing member.
    let (err, outputs) =
        run_once("task num\n  needs text: Text\n  gives Number\n  do\n    give text.to_number(text, 0)\n\nfn main\n  say num(\"41\")\n")
            .await;
    assert!(err.is_none(), "{err:?}");
    assert_eq!(outputs, vec!["41"]);

    // A non-member name is a method or property of the local value.
    let (err, outputs) =
        run_once("fn main\n  text = \"Ab\"\n  say text.lower()\n  say text.length\n").await;
    assert!(err.is_none(), "{err:?}");
    assert_eq!(outputs, vec!["ab", "2"]);

    let (err, outputs) =
        run_once("fn main\n  data = \"a,b\"\n  say data.split(\",\").length\n").await;
    assert!(err.is_none(), "{err:?}");
    assert_eq!(outputs, vec!["2"]);

    let (err, outputs) =
        run_once("fn main\n  knowledge = \"fact\"\n  say knowledge.length\n").await;
    assert!(err.is_none(), "{err:?}");
    assert_eq!(outputs, vec!["4"]);

    let (err, outputs) = run_once("fn main\n  web = \" hi \"\n  say web.trim()\n").await;
    assert!(err.is_none(), "{err:?}");
    assert_eq!(outputs, vec!["hi"]);

    // If neither exists it is an unknown method on the local value.
    let err = runtime_error("fn main\n  text = \"Ab\"\n  say text.nonsense()\n").await;
    match &err {
        RuntimeError::UnknownMethod { name } => assert_eq!(name, "text.nonsense()"),
        other => panic!("expected UnknownMethod, got {other:?}"),
    }
}

// ── Shared table: checker and runtime agree ──────────────────────

fn namespace_probe(ns: &str, member: &str, dir: &Path) -> String {
    match (ns, member) {
        ("command", m) => format!("command.{m}(\"h\")"),
        ("session", m) => format!("session.{m}(\"h\")"),
        ("data", "store") => "data.store(\"k\", \"v\")".to_string(),
        ("data", "get") => "data.get(\"k\")".to_string(),
        ("data", "list") => "data.list(\"k\")".to_string(),
        ("data", "delete") => "data.delete(\"k\")".to_string(),
        ("data", "embed") => "data.embed(\"text\")".to_string(),
        ("data", "search") => "data.search(\"text\")".to_string(),
        ("env", "get") => "env.get(\"FORGE_885_TEST_UNSET\", \"fallback\")".to_string(),
        ("file", "read") => format!("file.read(\"{}\")", forge_path(&dir.join("missing.txt"))),
        ("file", "write") => format!(
            "file.write(\"{}\", \"content\")",
            forge_path(&dir.join("out.txt"))
        ),
        ("json", "parse") => "json.parse(\"[]\", \"Note\")".to_string(),
        ("knowledge", "query") => "knowledge.query(query: \"q\", max_tokens: 10)".to_string(),
        ("knowledge", "list") => "knowledge.list(query: \"q\", limit: 5)".to_string(),
        ("knowledge", "open") => "knowledge.open(id: \"x\", max_tokens: 10)".to_string(),
        ("knowledge", "supersede") => "knowledge.supersede(id: \"x\", content: \"y\")".to_string(),
        ("proc", "exit") => "proc.exit(0)".to_string(),
        ("text", "to_number") => "text.to_number(\"12\")".to_string(),
        ("text", "replace") => "text.replace(\"abc\", \"a\", \"z\")".to_string(),
        ("text", "short_id") => "text.short_id()".to_string(),
        ("toml", "parse") => "toml.parse(\"a = 1\", \"Note\")".to_string(),
        ("web", "fetch") => "web.fetch(\"not a url\")".to_string(),
        ("web", "post") => "web.post(\"not a url\", \"body\")".to_string(),
        other => panic!("no runtime probe for {other:?}"),
    }
}

#[tokio::test]
async fn builtin_table_matches_checker_and_runtime() {
    let tmp = tempfile::tempdir().expect("tempdir");

    for spec in builtins::NAMESPACES {
        if spec.name == "skill" {
            // `skill` has no fixed members; the manifest decides.
            let src = "fn main\n  say skill.demo.run()\n";
            let ds = e173(src);
            assert!(ds.is_empty(), "dynamic skill call rejected: {ds:?}");
            let (err, _) = run_program(src, tmp.path()).await;
            if let Some(err) = err {
                assert_not_unknown(&err, "skill.demo.run()");
            }
            continue;
        }
        if spec.name == "llm" {
            // Members are language forms, not method syntax.
            for member in spec.members {
                let src = format!("fn main\n  say llm.{member}(\"x\")\n");
                assert!(
                    parse(&src).is_err(),
                    "language member {} must not parse as a method call",
                    member
                );
                let canonical = match *member {
                    "reason" => "fn main\n  say reason \"x\"\n",
                    "classify" => "fn main\n  say classify \"x\" into [\"a\"]\n",
                    other => panic!("no canonical form for llm.{other}"),
                };
                // The canonical form uses the member; only the table's
                // unknown-member check is asserted here.
                let ds = e173(canonical);
                assert!(ds.is_empty(), "llm.{member} form rejected: {ds:?}");
            }
        } else {
            for member in spec.members {
                let expr = namespace_probe(spec.name, member, tmp.path());
                let src = main_with(&format!("say {expr}"));
                let ds = e173(&src);
                assert!(
                    ds.is_empty(),
                    "checker rejects table entry {}.{}: {ds:?}",
                    spec.name,
                    member
                );
                let (err, _) = run_program(&src, tmp.path()).await;
                if let Some(err) = err {
                    assert_not_unknown(&err, &format!("{}.{}", spec.name, member));
                }
            }
        }
        // Unknown members are rejected by both sides with the same name.
        let unknown_src = main_with(&format!("say {}.zzz_nonsense(\"x\")", spec.name));
        let ds = e173(&unknown_src);
        assert_eq!(ds.len(), 1, "{}.zzz_nonsense: {ds:?}", spec.name);
        assert_eq!(
            ds[0].message,
            format!("unknown function `{}.zzz_nonsense`", spec.name)
        );
        let err = runtime_error(&unknown_src).await;
        match &err {
            RuntimeError::UnknownFunction { name } => assert_eq!(
                name,
                &format!("{}.zzz_nonsense", spec.name),
                "for:\n{unknown_src}"
            ),
            other => panic!(
                "expected UnknownFunction for {}.zzz_nonsense, got {other:?}",
                spec.name
            ),
        }
        assert_eq!(
            err.to_string(),
            format!("unknown function `{}.zzz_nonsense`", spec.name)
        );
    }
}

#[tokio::test]
async fn value_method_and_property_table_matches_checker_and_runtime() {
    let tmp = tempfile::tempdir().expect("tempdir");
    struct Receiver {
        var: &'static str,
        kind: Option<ReceiverKind>,
    }
    let receivers = [
        Receiver {
            var: "t",
            kind: Some(ReceiverKind::Text),
        },
        Receiver {
            var: "xs",
            kind: Some(ReceiverKind::Array),
        },
        Receiver {
            var: "n",
            kind: None,
        },
    ];
    let prefix = "fn main\n  t = \"Ab\"\n  xs = [1, 2]\n  n = 1\n";

    for spec in builtins::VALUE_METHODS {
        for receiver in &receivers {
            let allowed = spec.receivers.contains(&ReceiverKind::Any)
                || receiver
                    .kind
                    .is_some_and(|kind| spec.receivers.contains(&kind));
            if !allowed {
                continue;
            }
            let args = match spec.name {
                "contains" | "any" | "none" => {
                    if receiver.kind == Some(ReceiverKind::Text) {
                        "\"a\""
                    } else {
                        "1"
                    }
                }
                "split" | "join" => "\",\"",
                _ => "",
            };
            let src = format!("{prefix}  say {}.{}({args})\n", receiver.var, spec.name);
            let ds = e173(&src);
            assert!(
                ds.is_empty(),
                "checker rejects value method {} on {}: {ds:?}",
                spec.name,
                receiver.var
            );
            let (err, _) = run_program(&src, tmp.path()).await;
            assert!(
                err.is_none(),
                "runtime fails value method {} on {}: {err:?}\n{src}",
                spec.name,
                receiver.var
            );
        }
    }

    for spec in builtins::VALUE_PROPERTIES {
        for receiver in &receivers {
            let Some(kind) = receiver.kind else { continue };
            if !spec.receivers.contains(&kind) {
                continue;
            }
            let src = format!("{prefix}  say {}.{}\n", receiver.var, spec.name);
            let ds = e173(&src);
            assert!(
                ds.is_empty(),
                "checker rejects value property {} on {}: {ds:?}",
                spec.name,
                receiver.var
            );
            let (err, _) = run_program(&src, tmp.path()).await;
            assert!(
                err.is_none(),
                "runtime fails value property {} on {}: {err:?}\n{src}",
                spec.name,
                receiver.var
            );
        }
    }

    // Unknown method/property is rejected by both sides.
    let src = format!("{prefix}  say t.zzz_nonsense()\n");
    let ds = e173(&src);
    assert_eq!(ds.len(), 1, "{ds:?}");
    let err = runtime_error(&src).await;
    assert_eq!(err.to_string(), "unknown method `t.zzz_nonsense()`");

    let src = format!("{prefix}  say t.zzz_nonsense\n");
    let ds = e173(&src);
    assert_eq!(ds.len(), 1, "{ds:?}");
}
