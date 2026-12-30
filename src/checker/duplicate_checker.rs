use crate::ast::{Program, TopLevel};
use crate::{compose::top_level_named, diagnostic::Diagnostic};
use std::collections::HashMap;
const HELP: &str = "rename or remove the later declaration; top-level names and the `fn main` and `system` singletons may appear only once";
pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let source = std::fs::read_to_string(file).ok();
    let src = source.as_deref();
    let line = |offset| src.map_or(1, |s| crate::cli_output::line_col(s, offset).0);
    let diag = |message: String, span: std::ops::Range<usize>, label: &str| {
        Diagnostic::error("E170", file, message, span, label.to_string()).with_help(HELP)
    };
    let duplicate = |kind: &str, name: &str, span: std::ops::Range<usize>, line: u32| {
        let message = format!("duplicate {kind} `{name}`; first declared at line {line}");
        diag(message, span, &format!("duplicate {kind}"))
    };
    let (mut main, mut system) = (None, None);
    let mut names: HashMap<&str, u32> = HashMap::new();
    let mut diagnostics = Vec::new();
    for item in &program.items {
        if let TopLevel::FnMain(_) = &item.node {
            if let Some(first) = main {
                let start = item.span.start;
                let head = src.and_then(|s| s.get(start..item.span.end)).unwrap_or("");
                let end = start + head.find("main").map_or(7, |i| i + 4);
                let msg = format!("duplicate fn main declaration; first declared at line {first}");
                diagnostics.push(diag(msg, start..end, "duplicate fn main"));
            } else {
                main = Some(line(item.span.start));
            }
            continue;
        }
        let Some((name, kind)) = top_level_named(&item.node) else {
            continue;
        };
        let span = name.span.start..name.span.end;
        if matches!(&item.node, TopLevel::System(_)) {
            if let Some(first) = system {
                let first = names.get(name.node.as_str()).copied().unwrap_or(first);
                diagnostics.push(duplicate(kind, &name.node, span, first));
                continue;
            }
            system = Some(line(item.span.start));
        }
        if let Some(&first) = names.get(name.node.as_str()) {
            diagnostics.push(duplicate(kind, &name.node, span, first));
        } else {
            names.insert(name.node.as_str(), line(item.span.start));
        }
    }
    diagnostics
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::DiagnosticKind;
    use crate::parser::parse;

    fn check_source(source: &str) -> Vec<Diagnostic> {
        let program = parse(source).unwrap_or_else(|e| panic!("parse failed: {e}\n{source}"));
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("source.forge");
        std::fs::write(&path, source).expect("write source");
        check(&program, path.to_str().expect("utf-8 path"))
    }

    #[test]
    fn reports_every_named_kind_once_on_the_later_name() {
        let decls = [
            ("task", "task dup\n  do\n    say \"one\""),
            ("pure", "pure dup\n  gives Number\n  do\n    give 1"),
            ("flow", "flow dup\n  stage one\n    say \"one\""),
            ("agent", "agent dup\n  on start\n    say \"ready\""),
            (
                "pool",
                "pool dup\n  workers: worker * 1\n  strategy: majority",
            ),
            ("event", "event dup\n  field: Text"),
            ("states", "states dup\n  Idle -> Done"),
            ("type", "type dup\n  field: Text"),
            ("endpoint", "endpoint dup() -> Text\n  give \"ok\""),
            ("contract", "contract dup\n  can go() -> Text"),
            ("warden", "warden dup\n  manages [bot]"),
            ("system", "system dup"),
        ];
        for (kind, decl) in decls {
            let src = format!("{decl}\n\n{decl}\n");
            let ds = check_source(&src);
            assert_eq!(ds.len(), 1, "{kind}: {ds:?}");
            assert_eq!(ds[0].code, "E170", "{kind}");
            assert_eq!(&src[ds[0].span.clone()], "dup", "{kind}");
            assert!(ds[0].message.contains(kind), "{kind}: {}", ds[0].message);
            assert!(
                ds[0].message.contains("line 1"),
                "{kind}: {}",
                ds[0].message
            );
        }
    }

    #[test]
    fn reports_second_fn_main_on_its_header_and_second_system_with_another_name() {
        let src = "fn main\n  say \"one\"\n\nfn  main\n  say \"two\"\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(&src[ds[0].span.clone()], "fn  main");
        assert!(
            ds[0].message.contains("fn main") && ds[0].message.contains("line 1"),
            "{}",
            ds[0].message
        );

        let src = "system one\n\nsystem two\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(&src[ds[0].span.clone()], "two");
        assert_eq!(
            ds[0].message,
            "duplicate system `two`; first declared at line 1"
        );
    }

    #[test]
    fn second_system_reports_the_first_declaration_of_its_name() {
        let src = "task x\n  do\n    say \"one\"\n\nsystem y\n\nsystem x\n\nsystem z\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert_eq!(
            ds[0].message,
            "duplicate system `x`; first declared at line 1"
        );
        assert_eq!(
            ds[1].message,
            "duplicate system `z`; first declared at line 5"
        );
        assert_eq!(
            ds.iter().map(|d| &src[d.span.clone()]).collect::<Vec<_>>(),
            vec!["x", "z"]
        );
    }

    #[test]
    fn three_equal_declarations_give_two_errors() {
        let src = "task dup\n  do\n    say \"one\"\n\ntask dup\n  do\n    say \"two\"\n\ntask dup\n  do\n    say \"three\"\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert!(ds
            .iter()
            .all(|d| d.code == "E170" && d.message.contains("line 1")));
        assert_eq!(
            ds.iter().map(|d| &src[d.span.clone()]).collect::<Vec<_>>(),
            vec!["dup", "dup"]
        );

        let src = "system one\n\nsystem two\n\nsystem three\n";
        assert_eq!(check_source(src).len(), 2);
    }

    #[test]
    fn different_kinds_with_one_name_collide() {
        let src =
            "task shared\n  do\n    say \"one\"\n\nagent shared\n  on start\n    say \"two\"\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(&src[ds[0].span.clone()], "shared");
        assert!(ds[0].message.contains("duplicate agent `shared`"));
        assert!(ds[0].message.contains("line 1"));
    }

    #[test]
    fn same_name_in_nested_scopes_is_not_a_duplicate() {
        let src = "task item\n  needs item: Text\n  gives Text\n  do\n    give item\n\nevent shown\n  item: Text\n\ntype row\n  item: Text\n\nflow run\n  stage item\n    say \"one\"\n\nagent worker\n  on shown(item: Text)\n    say item\n\nfn main\n  say \"ok\"\n";
        let ds = check_source(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn message_names_the_line_of_the_first_declaration() {
        let src = "# leading note\n\ntask greet\n  do\n    say \"one\"\n\ntask greet\n  do\n    say \"two\"\n";
        let ds = check_source(src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(
            ds[0].message,
            "duplicate task `greet`; first declared at line 3"
        );
    }

    #[test]
    fn program_from_a_string_without_a_file_still_reports() {
        let src = "task dup\n  do\n    say \"one\"\n\ntask dup\n  do\n    say \"two\"\n";
        let program = parse(src).expect("parse failed");
        let ds = check(&program, "missing-test-file.forge");
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, "E170");
        assert!(matches!(ds[0].kind, DiagnosticKind::Error));
    }
}
