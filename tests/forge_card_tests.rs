// FORGE card conformance — issue #480.
// Every fenced `forge` block in docs/forge-card.md must parse and check clean
// (the same path `forge check` takes), and every `forge-error` block must fail.
// The card's promise is that an agent reading only the card is never taught code
// the compiler rejects, so the card is only as good as this test.

use std::path::PathBuf;

use forge::checker;
use forge::checker::boundary_checker;
use forge::diagnostic::{Diagnostic, DiagnosticKind};
use forge::resolver::{CapabilityRegistry, CheckContext};

const CARD: &str = "docs/forge-card.md";
const README: &str = "README.md";
/// The installable `write-forge` agent skill ships its own copy of the card
/// (#482): `npx skills add ncmlabs/forge` installs a skill directory, so the
/// card has to travel with it. `skill_card_copy_matches_the_card` keeps the two
/// byte-identical.
const SKILL_CARD: &str = "skills/write-forge/forge-card.md";
const MAX_CARD_LINES: usize = 300;

/// A fenced block: its info string, the 1-based line where its body starts, and the body.
struct Snippet {
    info: String,
    line: usize,
    source: String,
}

fn read_source(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
}

fn card_source() -> String {
    read_source(CARD)
}

/// Split markdown into fenced blocks, tagging each with the fence info string.
fn snippets(markdown: &str) -> Vec<Snippet> {
    let mut blocks = Vec::new();
    let mut open: Option<Snippet> = None;

    for (index, line) in markdown.lines().enumerate() {
        if let Some(info) = line.strip_prefix("```") {
            match open.take() {
                Some(done) => blocks.push(done),
                None => {
                    open = Some(Snippet {
                        info: info.trim().to_string(),
                        line: index + 2,
                        source: String::new(),
                    })
                }
            }
            continue;
        }
        if let Some(block) = open.as_mut() {
            block.source.push_str(line);
            block.source.push('\n');
        }
    }

    assert!(open.is_none(), "unclosed fenced block");
    blocks
}

/// The parse + resolve + check path of `check_single` in
/// `tests/conformance_runner.rs` — what a single-file `forge check` runs.
/// The parse failure is returned as text instead of panicking so that
/// intentionally broken (`forge-error`) blocks can be asserted on too.
fn check_single(source: &str, filename: &str) -> Result<Vec<Diagnostic>, String> {
    let program = forge::parser::parse(source).map_err(|e| format!("{e:?}"))?;
    let mut diags = checker::check_all(&program, filename);
    diags.extend(boundary_checker::check(&[(&program, filename)]));
    if let Err(errors) = CheckContext::new(filename).check(&program) {
        let registry = CapabilityRegistry::builtin();
        diags.extend(errors.iter().map(|e| e.to_diagnostic(filename, &registry)));
    }
    Ok(diags)
}

fn blocks_with_info(doc: &str, info: &str) -> Vec<Snippet> {
    snippets(&read_source(doc))
        .into_iter()
        .filter(|block| block.info == info)
        .collect()
}

#[test]
fn card_is_at_most_300_lines() {
    let lines = card_source().lines().count();
    assert!(
        lines <= MAX_CARD_LINES,
        "{CARD} is {lines} lines; the card must stay at or under {MAX_CARD_LINES}"
    );
}

#[test]
fn skill_card_copy_matches_the_card() {
    let read = |relative: &str| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
        std::fs::read(&path).unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
    };
    assert!(
        read(SKILL_CARD) == read(CARD),
        "{SKILL_CARD} has drifted from {CARD} — copy the card again: cp {CARD} {SKILL_CARD}"
    );
}

#[test]
fn every_forge_snippet_checks_clean() {
    assert_forge_snippets_clean(CARD, 10);
}

#[test]
fn every_readme_forge_snippet_checks_clean() {
    assert_forge_snippets_clean(README, 6);
}

fn assert_forge_snippets_clean(doc: &str, at_least: usize) {
    let checked = blocks_with_info(doc, "forge");
    // Guard against the extractor silently matching nothing after a rewrite.
    assert!(
        checked.len() >= at_least,
        "expected at least {at_least} `forge` snippets in {doc}, found {}",
        checked.len()
    );

    let mut failures = Vec::new();
    for (index, block) in checked.iter().enumerate() {
        let filename = format!("{doc}#forge-{}", index + 1);
        match check_single(&block.source, &filename) {
            Err(parse_error) => failures.push(format!(
                "{doc}:{} (forge-{}): parse failed: {parse_error}",
                block.line,
                index + 1
            )),
            // `forge check` exits non-zero on warnings too, so these stay
            // diagnostic-free, not merely error-free.
            Ok(diags) if !diags.is_empty() => failures.push(format!(
                "{doc}:{} (forge-{}): {} diagnostic(s): {}",
                block.line,
                index + 1,
                diags.len(),
                diags
                    .iter()
                    .map(|d| d.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
            Ok(_) => {}
        }
    }

    assert!(
        failures.is_empty(),
        "every `forge` snippet in {doc} must check clean:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_toml_snippet_parses() {
    let mut count = 0;
    for doc in [CARD, README, "docs/forge-reference.md"] {
        for block in blocks_with_info(doc, "toml") {
            count += 1;
            if let Err(e) = toml::from_str::<toml::Table>(&block.source) {
                panic!("{doc}:{}: {e}", block.line);
            }
        }
    }
    assert!(count > 0, "no toml snippets found");
}

#[test]
fn every_forge_error_snippet_fails() {
    let expected = blocks_with_info(CARD, "forge-error");
    assert!(
        expected.len() >= 2,
        "expected at least 2 `forge-error` snippets in {CARD}, found {}",
        expected.len()
    );

    let mut failures = Vec::new();
    for (index, block) in expected.iter().enumerate() {
        let filename = format!("{CARD}#forge-error-{}", index + 1);
        match check_single(&block.source, &filename) {
            // A parse failure is a legitimate way for a syntax-trap block to fail.
            Err(_) => {}
            Ok(diags) if !diags.iter().any(|d| d.kind == DiagnosticKind::Error) => {
                failures.push(format!(
                    "{CARD}:{} (forge-error-{}): expected a checker error, found {} diagnostic(s)",
                    block.line,
                    index + 1,
                    diags.len()
                ))
            }
            Ok(_) => {}
        }
    }

    assert!(
        failures.is_empty(),
        "every `forge-error` snippet in the card must fail:\n{}",
        failures.join("\n")
    );
}
