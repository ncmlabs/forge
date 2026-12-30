// FORGE multi-file composition engine
// See issue #74 for specification

use std::collections::HashMap;

use crate::ast::{AgentDecl, Program, Spanned, StatesDecl, TopLevel};
use crate::diagnostic::Diagnostic;

// ── Types ─────────────────────────────────────────────────────

/// A parsed source file ready for composition.
pub struct SourceFile {
    pub path: String,
    pub source: String,
    pub program: Program,
}

/// Result of merging multiple source files into one program.
#[derive(Debug)]
pub struct ComposedProgram {
    pub program: Program,
    /// File path → source text, for diagnostic rendering.
    pub sources: HashMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ComposeError {
    #[error("duplicate symbol `{name}` defined in {}", pair(file1, file2))]
    DuplicateSymbol {
        name: String,
        file1: String,
        file2: String,
    },

    #[error("multiple `fn main` blocks found: {}", pair(file1, file2))]
    MultipleFnMain { file1: String, file2: String },

    #[error("multiple `system` declarations found: {}", pair(file1, file2))]
    MultipleSystem { file1: String, file2: String },

    #[error("parse error in {file}: {message}")]
    ParseError { file: String, message: String },
}

fn pair(file1: &str, file2: &str) -> String {
    if file1 == file2 {
        file1.to_string()
    } else {
        format!("{file1} and {file2}")
    }
}

// ── Core merge ────────────────────────────────────────────────

/// Merge multiple parsed programs into a single program.
///
/// Rules:
/// - At most one `fn main` across all files
/// - At most one `system` declaration across all files
/// - No duplicate top-level symbol names (task, pure, flow, agent, pool, etc.)
/// - `use` declarations pass through (resolver validates per-file)
/// - Merged program has `boundary: None` (boundary checker runs on pre-merge programs)
pub fn merge_programs(files: &[SourceFile]) -> Result<ComposedProgram, Vec<ComposeError>> {
    let mut errors = Vec::new();
    let mut symbols: HashMap<String, &str> = HashMap::new(); // name → origin file
    let mut fn_main_file: Option<&str> = None;
    let mut system_file: Option<&str> = None;
    let mut all_items: Vec<Spanned<TopLevel>> = Vec::new();
    let mut sources = HashMap::new();

    for file in files {
        sources.insert(file.path.clone(), file.source.clone());

        for item in &file.program.items {
            let mut same_file_system = false;
            // Check singletons
            match &item.node {
                TopLevel::FnMain(_) => {
                    if let Some(prev) = fn_main_file {
                        errors.push(ComposeError::MultipleFnMain {
                            file1: prev.to_string(),
                            file2: file.path.clone(),
                        });
                    } else {
                        fn_main_file = Some(&file.path);
                    }
                }
                TopLevel::System(_) => {
                    if let Some(prev) = system_file {
                        same_file_system = prev == file.path;
                        errors.push(ComposeError::MultipleSystem {
                            file1: prev.to_string(),
                            file2: file.path.clone(),
                        });
                    } else {
                        system_file = Some(&file.path);
                    }
                }
                _ => {}
            }

            // Check named symbols for duplicates (skip Use, FnMain, Import)
            if let Some((name, _)) = top_level_named(&item.node).filter(|_| !same_file_system) {
                check_symbol(&name.node, &file.path, &mut symbols, &mut errors);
            }

            all_items.push(item.clone());
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let program = Program {
        boundary: None,
        items: all_items,
    };

    Ok(ComposedProgram { program, sources })
}

fn check_symbol<'a>(
    name: &str,
    file: &'a str,
    symbols: &mut HashMap<String, &'a str>,
    errors: &mut Vec<ComposeError>,
) {
    if let Some(prev_file) = symbols.get(name) {
        errors.push(ComposeError::DuplicateSymbol {
            name: name.to_string(),
            file1: prev_file.to_string(),
            file2: file.to_string(),
        });
    } else {
        symbols.insert(name.to_string(), file);
    }
}

/// Check whether a top-level item has a named symbol (used for counting).
pub fn top_level_has_name(item: &TopLevel) -> bool {
    top_level_named(item).is_some()
}

/// Extract the name span and source kind; None for Use, FnMain and Import.
pub(crate) fn top_level_named(item: &TopLevel) -> Option<(&Spanned<String>, &'static str)> {
    match item {
        TopLevel::Task(d) => Some((&d.name, "task")),
        TopLevel::Pure(d) => Some((&d.name, "pure")),
        TopLevel::Flow(d) => Some((&d.name, "flow")),
        TopLevel::Agent(d) => Some((&d.name, "agent")),
        TopLevel::Pool(d) => Some((&d.name, "pool")),
        TopLevel::Event(d) => Some((&d.name, "event")),
        TopLevel::States(d) => Some((&d.name, "states")),
        TopLevel::TypeDef(d) => Some((&d.name, "type")),
        TopLevel::Endpoint(d) => Some((&d.name, "endpoint")),
        TopLevel::Contract(d) => Some((&d.name, "contract")),
        TopLevel::Warden(d) => Some((&d.name, "warden")),
        TopLevel::System(d) => Some((&d.name, "system")),
        TopLevel::Use(_) | TopLevel::FnMain(_) | TopLevel::Import(_) => None,
    }
}

// ── Composed checking (#516, #519) ────────────────────────────

/// Check a multi-file project as one composed program (#516), naming the source
/// file of every diagnostic (#519).
///
/// Each source is reparsed at a cumulative base offset, so the spans in the
/// merged program are unique across files. `check_all` then runs once — a
/// lifecycle declared in one file resolves from another — and every diagnostic
/// is rebased onto the source it came from. The `SourceFile` programs used to
/// run the project stay parsed at offset 0.
pub fn check_composed(files: &[SourceFile]) -> Result<Vec<Diagnostic>, Vec<ComposeError>> {
    let mut programs = Vec::with_capacity(files.len());
    let mut bases = Vec::with_capacity(files.len()); // (path, base, source len)
    let mut base = 0;

    for file in files {
        let program = match crate::parser::parse_at(&file.source, base) {
            Ok(program) => program,
            // Unreachable from the CLI: the file parsed before it got here. A
            // parse error is still a diagnostic, never a panic.
            Err(e) => return Ok(vec![e.to_diagnostic(&file.path)]),
        };
        bases.push((file.path.as_str(), base, file.source.len()));
        programs.push(SourceFile {
            path: file.path.clone(),
            source: file.source.clone(),
            program,
        });
        base += file.source.len() + 1;
    }

    let composed = merge_programs(&programs)?;
    // No file name of its own: every diagnostic is attributed below.
    let mut diagnostics = crate::checker::check_all(&composed.program, "");

    for diag in &mut diagnostics {
        if let Some((path, base, len)) = bases
            .iter()
            .rev()
            .find(|(_, base, len)| diag.span.start >= *base && diag.span.start <= base + len)
        {
            diag.span = (diag.span.start - base)..(diag.span.end.saturating_sub(*base)).min(*len);
            diag.file = path.to_string();
        }
    }

    Ok(diagnostics)
}

// ── Public helpers for generated binaries ─────────────────────

/// Merge `files` into one program, reparsing each at a cumulative base
/// (a one-byte `"\n"` separator between files) so spans are unique across
/// files and a span→file map such as `TaskExecutor::with_sources` can
/// name the file and local line/column. Unlike the offset-0 programs in
/// `files`, these spans are not local to any one file.
pub fn merge_programs_with_bases(
    files: &[SourceFile],
) -> Result<ComposedProgram, Vec<ComposeError>> {
    let mut programs = Vec::with_capacity(files.len());
    let mut base = 0;
    for file in files {
        let program = crate::parser::parse_at(&file.source, base).map_err(|e| {
            vec![ComposeError::ParseError {
                file: file.path.clone(),
                message: e.to_string(),
            }]
        })?;
        programs.push(SourceFile {
            path: file.path.clone(),
            source: file.source.clone(),
            program,
        });
        base += file.source.len() + 1;
    }
    merge_programs(&programs)
}

/// Parse embedded (filename, content) pairs and merge into a single Program.
/// Used by generated binaries that embed .forge sources via `include_str!`.
/// Sources are parsed at cumulative bases matching the `"\n"`-joined text
/// generated code passes to `with_sources`, so runtime locations stay
/// per-file instead of becoming byte ranges into the joined text.
pub fn parse_and_merge_sources(sources: &[(&str, &str)]) -> Result<Program, String> {
    let files: Vec<SourceFile> = sources
        .iter()
        .map(|(name, content)| SourceFile {
            path: (*name).to_string(),
            source: (*content).to_string(),
            program: Program {
                boundary: None,
                items: Vec::new(),
            },
        })
        .collect();
    merge_programs_with_bases(&files)
        .map(|composed| composed.program)
        .map_err(|errs| {
            errs.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
}

/// Find the (first or named) agent declaration in a merged program.
pub fn find_agent(program: &Program, name: Option<&str>) -> Option<AgentDecl> {
    program.items.iter().find_map(|item| match &item.node {
        TopLevel::Agent(a) => {
            if let Some(n) = name {
                if a.name.node == n {
                    Some(a.as_ref().clone())
                } else {
                    None
                }
            } else {
                Some(a.as_ref().clone())
            }
        }
        _ => None,
    })
}

/// Find a states declaration by name, or the first one if no name given.
pub fn find_states(program: &Program, name: Option<&str>) -> Option<StatesDecl> {
    program.items.iter().find_map(|item| match &item.node {
        TopLevel::States(s) => {
            if let Some(n) = name {
                if s.name.node == n {
                    Some(s.clone())
                } else {
                    None
                }
            } else {
                Some(s.clone())
            }
        }
        _ => None,
    })
}

// ── Program kind detection ────────────────────────────────────

/// The detected execution mode of a merged FORGE program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramKind {
    /// Has `fn main` — standard executable.
    Executable,
    /// Has agent(s) but no `fn main` — agent CLI with handler subcommands.
    AgentCli,
    /// Has endpoint(s) — HTTP server.
    Server,
    /// Has `system` declaration.
    System,
}

/// Detect the program kind from a (merged) program's top-level declarations.
///
/// Priority: fn main → system → endpoints → agent.
pub fn detect_kind(program: &Program) -> Option<ProgramKind> {
    let mut has_fn_main = false;
    let mut has_system = false;
    let mut has_endpoints = false;
    let mut has_agent = false;

    for item in &program.items {
        match &item.node {
            TopLevel::FnMain(_) => has_fn_main = true,
            TopLevel::System(_) => has_system = true,
            TopLevel::Endpoint(_) => has_endpoints = true,
            TopLevel::Agent(_) => has_agent = true,
            _ => {}
        }
    }

    if has_fn_main {
        Some(ProgramKind::Executable)
    } else if has_system && !has_agent && !has_endpoints {
        // Pure system declarations (no fallback to agent/server mode)
        Some(ProgramKind::System)
    } else if has_endpoints {
        Some(ProgramKind::Server)
    } else if has_agent {
        Some(ProgramKind::AgentCli)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_source(name: &str, source: &str) -> SourceFile {
        let program = crate::parser::parse(source).expect("parse failed");
        SourceFile {
            path: name.to_string(),
            source: source.to_string(),
            program,
        }
    }

    #[test]
    fn merge_two_files() {
        let a = parse_source(
            "a.forge",
            "use\n  llm.reason\n\ntask greet\n  needs name: Text\n  gives Text\n  do\n    result = reason \"Say hello to {name}\"\n    give result\n",
        );
        let b = parse_source(
            "b.forge",
            "use\n  llm.reason\n\npure double\n  needs n: Number\n  gives Number\n  do\n    give n * 2\n",
        );

        let composed = merge_programs(&[a, b]).expect("merge should succeed");
        // Both files' items present
        let names: Vec<_> = composed
            .program
            .items
            .iter()
            .filter_map(|i| top_level_named(&i.node).map(|(name, _)| name.node.as_str()))
            .collect();
        assert!(names.contains(&"greet"));
        assert!(names.contains(&"double"));
    }

    #[test]
    fn rejects_duplicate_symbols() {
        let a = parse_source(
            "a.forge",
            "use\n  llm.reason\n\ntask greet\n  needs name: Text\n  gives Text\n  do\n    result = reason \"hello {name}\"\n    give result\n",
        );
        let b = parse_source(
            "b.forge",
            "use\n  llm.reason\n\ntask greet\n  needs name: Text\n  gives Text\n  do\n    result = reason \"hi {name}\"\n    give result\n",
        );

        let err = merge_programs(&[a, b]).unwrap_err();
        assert_eq!(err.len(), 1);
        assert!(err[0].to_string().contains("duplicate symbol `greet`"));
    }

    #[test]
    fn rejects_multiple_fn_main() {
        let a = parse_source("a.forge", "fn main\n  say \"hello\"\n");
        let b = parse_source("b.forge", "fn main\n  say \"world\"\n");

        let err = merge_programs(&[a, b]).unwrap_err();
        assert!(err
            .iter()
            .any(|e| matches!(e, ComposeError::MultipleFnMain { .. })));
    }

    #[test]
    fn detect_kind_executable() {
        let f = parse_source("test.forge", "fn main\n  say \"hello\"\n");
        assert_eq!(detect_kind(&f.program), Some(ProgramKind::Executable));
    }

    #[test]
    fn detect_kind_agent_cli() {
        let f = parse_source(
            "test.forge",
            "use\n  llm.reason\n\nagent bot\n  on greet(name: Text)\n    result = reason \"hello {name}\"\n    say result\n",
        );
        assert_eq!(detect_kind(&f.program), Some(ProgramKind::AgentCli));
    }

    #[test]
    fn single_file_merge() {
        let f = parse_source("hello.forge", "fn main\n  say \"hello world\"\n");
        let composed = merge_programs(&[f]).expect("single file merge should work");
        assert_eq!(
            detect_kind(&composed.program),
            Some(ProgramKind::Executable)
        );
    }

    #[test]
    fn same_file_merge_errors_name_the_file_once() {
        let f = parse_source(
            "a.forge",
            "task greet\n  do\n    say \"hi\"\n\ntask greet\n  do\n    say \"hello\"\n",
        );
        let err = merge_programs(&[f]).unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(
            err[0].to_string(),
            "duplicate symbol `greet` defined in a.forge"
        );

        let f = parse_source(
            "a.forge",
            "fn main\n  say \"hi\"\n\nfn main\n  say \"bye\"\n",
        );
        let err = merge_programs(&[f]).unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(
            err[0].to_string(),
            "multiple `fn main` blocks found: a.forge"
        );
    }

    #[test]
    fn same_file_system_duplicate_is_reported_once() {
        for source in ["system one\n\nsystem one\n", "system one\n\nsystem two\n"] {
            let f = parse_source("a.forge", source);
            let err = merge_programs(&[f]).unwrap_err();
            assert_eq!(err.len(), 1, "{err:?}");
            assert_eq!(
                err[0].to_string(),
                "multiple `system` declarations found: a.forge"
            );
        }
    }

    #[test]
    fn check_composed_checks_across_files() {
        // `b.forge` uses a lifecycle declared in `a.forge`: composed, it resolves.
        let a = parse_source("a.forge", "states Greeting\n  idle -> greeting\n");
        let b = parse_source(
            "b.forge",
            "agent bot\n  lifecycle: Greeting\n\n  on start()\n    say \"hi\"\n",
        );

        let diagnostics = check_composed(&[a, b]).expect("compose should succeed");
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.kind == crate::diagnostic::DiagnosticKind::Error)
            .collect();
        assert!(
            errors.is_empty(),
            "cross-file lifecycle must resolve: {errors:?}"
        );
    }

    #[test]
    fn check_composed_attributes_a_diagnostic_to_its_file() {
        let a = parse_source("a.forge", "task greet\n  do\n    say \"hi\"\n");
        let b_source = "agent bot\n  lifecycle: Missing\n\n  on start()\n    say \"hi\"\n";
        let b = parse_source("b.forge", b_source);

        let diagnostics = check_composed(&[a, b]).expect("compose should succeed");
        let diag = diagnostics
            .iter()
            .find(|d| d.code == "E040")
            .unwrap_or_else(|| panic!("expected an E040 diagnostic, got {diagnostics:?}"));
        assert_eq!(diag.file, "b.forge");
        assert_eq!(
            b_source.get(diag.span.clone()),
            Some("Missing"),
            "span {:?} must slice the offending text out of b.forge",
            diag.span
        );
    }
}
