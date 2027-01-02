// `forge explain` binary tests (#474): every registered diagnostic code must be
// explainable from the CLI, and unknown codes must fail loudly.

use forge::checker::check_all;
use forge::diagnostic::DiagnosticKind;
use forge::diagnostic_codes::{lookup, CODES};
use forge::parser::parse;

fn forge(args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .output()
        .expect("failed to execute forge binary")
}

#[test]
fn explain_prints_title_and_snippets() {
    let output = forge(&["explain", "E030"]);
    assert!(
        output.status.success(),
        "forge explain E030 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("E030"), "stdout: {stdout}");
    assert!(stdout.contains(" — "), "stdout: {stdout}");
    assert!(stdout.contains("Wrong:"), "stdout: {stdout}");
    assert!(stdout.contains("Right:"), "stdout: {stdout}");
}

#[test]
fn explain_w073_covers_recall_and_knowledge_calls() {
    let output = forge(&["explain", "W073"]);
    assert!(
        output.status.success(),
        "forge explain W073 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("recall"), "stdout: {stdout}");
    assert!(stdout.contains("knowledge.query"), "stdout: {stdout}");
    assert!(stdout.contains("knowledge.list"), "stdout: {stdout}");
    assert!(stdout.contains("knowledge.open"), "stdout: {stdout}");
    assert!(stdout.contains("knowledge.supersede"), "stdout: {stdout}");
}

#[test]
fn explain_w020_names_unknown_confidence_and_else() {
    let output = forge(&["explain", "W020"]);
    assert!(
        output.status.success(),
        "forge explain W020 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("unknown"), "stdout: {stdout}");
    assert!(stdout.contains("else"), "stdout: {stdout}");
    assert!(stdout.contains("sure"), "stdout: {stdout}");
    assert!(stdout.contains("unreliable"), "stdout: {stdout}");
}

#[test]
fn explain_works_for_every_registered_code() {
    for info in CODES {
        let output = forge(&["explain", info.code]);
        assert!(
            output.status.success(),
            "forge explain {} failed: {}",
            info.code,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(info.code) && stdout.contains(info.title),
            "forge explain {} printed: {stdout}",
            info.code
        );
    }
}

#[test]
fn explain_unknown_code_exits_one() {
    let output = forge(&["explain", "E999"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown code E999") && stderr.contains("forge explain --list"),
        "stderr: {stderr}"
    );
}

#[test]
fn explain_list_prints_every_code() {
    let output = forge(&["explain", "--list"]);
    assert!(
        output.status.success(),
        "forge explain --list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for info in CODES {
        assert!(
            stdout.contains(&format!("{} — {}", info.code, info.title)),
            "missing {} from --list output",
            info.code
        );
    }
}

fn snippet_pair(code: &str) -> (String, String) {
    let info = lookup(code).unwrap_or_else(|| panic!("{code} missing from CODES"));
    let wrong_marker = "Wrong:\n";
    let right_marker = "\n\nRight:\n";
    let wrong_start = info
        .explain
        .find(wrong_marker)
        .unwrap_or_else(|| panic!("{code} has no Wrong: block"))
        + wrong_marker.len();
    let right_rel = info.explain[wrong_start..]
        .find(right_marker)
        .unwrap_or_else(|| panic!("{code} has no Right: block"));
    let wrong_end = wrong_start + right_rel;
    let right_start = wrong_end + right_marker.len();
    (
        format!("{}\n", &info.explain[wrong_start..wrong_end]),
        format!("{}\n", &info.explain[right_start..]),
    )
}

#[test]
fn correlate_code_snippets_report_their_code_and_right_passes_check() {
    for code in ["E135", "E138", "E139", "E169", "E170"] {
        let (wrong, right) = snippet_pair(code);

        let program = parse(&wrong)
            .unwrap_or_else(|e| panic!("{code} Wrong snippet does not parse: {e}\n{wrong}"));
        let diags = check_all(&program, "wrong.forge");
        let codes: Vec<&str> = diags
            .iter()
            .filter(|d| matches!(d.kind, DiagnosticKind::Error))
            .map(|d| d.code)
            .collect();
        assert_eq!(
            codes,
            vec![code],
            "{code} Wrong must report only the explained correlate code: {diags:#?}"
        );

        let program = parse(&right)
            .unwrap_or_else(|e| panic!("{code} Right snippet does not parse: {e}\n{right}"));
        let diags = check_all(&program, "right.forge");
        assert!(
            diags.is_empty(),
            "{code} Right must pass forge check, got: {diags:#?}"
        );
    }
}

#[test]
fn w091_snippets_report_their_code_and_right_passes_check() {
    let (wrong, right) = snippet_pair("W091");

    let program =
        parse(&wrong).unwrap_or_else(|e| panic!("W091 Wrong snippet does not parse: {e}\n{wrong}"));
    let diags = check_all(&program, "wrong.forge");
    let codes: Vec<&str> = diags
        .iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Warning))
        .map(|d| d.code)
        .collect();
    assert_eq!(
        codes,
        vec!["W091"],
        "W091 Wrong must report only W091: {diags:#?}"
    );

    let program =
        parse(&right).unwrap_or_else(|e| panic!("W091 Right snippet does not parse: {e}\n{right}"));
    let diags = check_all(&program, "right.forge");
    assert!(
        diags.is_empty(),
        "W091 Right must pass forge check, got: {diags:#?}"
    );
}

#[test]
fn e020_snippets_report_their_code_and_right_passes_check() {
    let (wrong, right) = snippet_pair("E020");

    let program =
        parse(&wrong).unwrap_or_else(|e| panic!("E020 Wrong snippet does not parse: {e}\n{wrong}"));
    let diags = check_like_forge_check(&program, "wrong.forge");
    let codes: Vec<&str> = diags
        .iter()
        .filter(|d| matches!(d.kind, DiagnosticKind::Error))
        .map(|d| d.code)
        .collect();
    assert_eq!(
        codes,
        vec!["E020"],
        "E020 Wrong must report only E020: {diags:#?}"
    );

    let program =
        parse(&right).unwrap_or_else(|e| panic!("E020 Right snippet does not parse: {e}\n{right}"));
    let diags = check_like_forge_check(&program, "right.forge");
    assert!(
        diags.is_empty(),
        "E020 Right must pass forge check, got: {diags:#?}"
    );
}

fn check_like_forge_check(
    program: &forge::ast::Program,
    file: &str,
) -> Vec<forge::diagnostic::Diagnostic> {
    let mut diags = match forge::resolver::CheckContext::new(file).check(program) {
        Ok(()) => Vec::new(),
        Err(errors) => {
            let registry = forge::resolver::CapabilityRegistry::builtin();
            errors
                .iter()
                .map(|e| e.to_diagnostic(file, &registry))
                .collect()
        }
    };
    diags.extend(check_all(program, file));
    diags.extend(forge::checker::boundary_checker::check(&[(program, file)]));
    diags
}
