use ariadne::{Color, Config, IndexType, Label, Report, ReportKind, Source};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticKind {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    /// Stable code from [`crate::diagnostic_codes::CODES`] (e.g. `E030`).
    pub code: &'static str,
    pub message: String,
    pub file: String,
    pub span: Range<usize>,
    pub label: String,
    pub help: Option<String>,
}

impl Diagnostic {
    /// Build an error diagnostic. `code` must be registered in
    /// [`crate::diagnostic_codes::CODES`].
    pub fn error(
        code: &'static str,
        file: impl Into<String>,
        message: impl Into<String>,
        span: Range<usize>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            kind: DiagnosticKind::Error,
            code,
            message: message.into(),
            file: file.into(),
            span,
            label: label.into(),
            help: None,
        }
    }

    /// Build a warning diagnostic. `code` must be registered in
    /// [`crate::diagnostic_codes::CODES`].
    pub fn warning(
        code: &'static str,
        file: impl Into<String>,
        message: impl Into<String>,
        span: Range<usize>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            kind: DiagnosticKind::Warning,
            code,
            message: message.into(),
            file: file.into(),
            span,
            label: label.into(),
            help: None,
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Render to stderr, coloured only when stderr is an interactive terminal
    /// and `NO_COLOR` is unset (#474).
    pub fn render(&self, source: &str) {
        let color = std::io::IsTerminal::is_terminal(&std::io::stderr())
            && std::env::var_os("NO_COLOR").is_none();
        let _ = self.render_to(source, color, &mut std::io::stderr());
    }

    /// Render this diagnostic against `source`. The real file path is used as
    /// the ariadne source id, so output names the file instead of `<unknown>`.
    pub fn render_to(
        &self,
        source: &str,
        color: bool,
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        let kind = match self.kind {
            DiagnosticKind::Error => ReportKind::Error,
            DiagnosticKind::Warning => ReportKind::Warning,
        };

        // Clamp the span to the byte length of `source` and to char boundaries, so
        // neither an out-of-range span nor one that belongs to another file of a
        // composed program can panic ariadne by slicing a multi-byte character.
        let start = floor_char_boundary(source, self.span.start);
        let end = floor_char_boundary(source, self.span.end).max(start);
        let clamped = start..end;

        let mut builder = Report::build(kind, (self.file.as_str(), clamped.clone()))
            .with_code(self.code)
            .with_message(&self.message)
            .with_config(
                Config::default()
                    .with_color(color)
                    // Every FORGE span is a byte range (pest offsets), so ariadne
                    // must count bytes, not chars (#513).
                    .with_index_type(IndexType::Byte),
            )
            .with_label(
                Label::new((self.file.as_str(), clamped))
                    .with_message(&self.label)
                    .with_color(Color::Red),
            );

        if let Some(help) = &self.help {
            builder = builder.with_help(help);
        }

        builder
            .finish()
            .write((self.file.as_str(), Source::from(source)), out)
    }
}

/// Fixed diagnostic order: file in the order given, then source position, then
/// code, then message. Files not in `file_order` sort after them by path.
pub fn sort_diagnostics(diagnostics: &mut [Diagnostic], file_order: &[&str]) {
    let rank = |file: &str| {
        file_order
            .iter()
            .position(|ordered| *ordered == file)
            .unwrap_or(file_order.len())
    };
    diagnostics.sort_by(|a, b| {
        rank(&a.file)
            .cmp(&rank(&b.file))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.span.start.cmp(&b.span.start))
            .then_with(|| a.span.end.cmp(&b.span.end))
            .then_with(|| a.code.cmp(b.code))
            .then_with(|| a.message.cmp(&b.message))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.help.cmp(&b.help))
    });
}

pub fn render_diagnostics(source: &str, diagnostics: &[Diagnostic]) {
    for diag in diagnostics {
        diag.render(source);
    }
}

/// Largest char boundary at or below `offset` (and at most `source.len()`).
fn floor_char_boundary(source: &str, mut offset: usize) -> usize {
    offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_creates_warning_kind() {
        let diag = Diagnostic::warning("W040", "test.forge", "unused state", 0..5, "not reachable");
        assert!(matches!(diag.kind, DiagnosticKind::Warning));
        assert_eq!(diag.code, "W040");
        assert_eq!(diag.message, "unused state");
    }

    #[test]
    fn render_to_names_the_real_file_and_code_without_ansi() {
        let source = "agent a\n  on start\n    say \"hi\"\n";
        let diag = Diagnostic::error(
            "E030",
            "src/example.forge",
            "pure function `f` cannot use `reason`",
            0..7,
            "here",
        );
        let mut out = Vec::new();
        diag.render_to(source, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("src/example.forge"), "output: {text}");
        assert!(text.contains("E030"), "output: {text}");
        assert!(!text.contains('\x1b'), "output has ANSI: {text:?}");
    }

    #[test]
    fn render_to_reports_byte_positions_after_multibyte_text() {
        // Spans are byte ranges (pest offsets), so a line containing multi-byte
        // characters must not shift the rendered line:column (#513).
        let source = "# ── héllo ──\npure f\n  gives Int\n  do\n    give nope(1)\n";
        let start = source.find("nope").expect("source contains `nope`");
        let diag = Diagnostic::error(
            "E030",
            "src/example.forge",
            "unknown function `nope`",
            start..start + "nope".len(),
            "here",
        );
        let mut out = Vec::new();
        diag.render_to(source, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(":5:10"), "output: {text}");
    }

    #[test]
    fn render_to_counts_char_columns_for_multibyte_text() {
        // ariadne prints character columns even with `IndexType::Byte`; JSON
        // (`cli_output::line_col`) prints byte columns. Text output must stay
        // char-columned and point at `nope` below, i.e. line 1, column 3.
        let source = "─ nope\n";
        let start = source.find("nope").expect("source contains `nope`");
        let diag = Diagnostic::error(
            "E030",
            "src/example.forge",
            "unknown function `nope`",
            start..start + "nope".len(),
            "here",
        );
        let mut out = Vec::new();
        diag.render_to(source, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(":1:3"), "output: {text}");
    }

    #[test]
    fn render_to_clamps_spans_inside_a_multibyte_char() {
        // `forge build` names merged-program diagnostics after the first source
        // file, so a diagnostic can carry a span that belongs to another file and
        // has both ends inside a multi-byte character. Rendering it must not
        // panic and must fall back to the character's own line (#513).
        let source = "# ── Endpoints ──\nendpoint status() -> Text\n";
        let diag = Diagnostic::warning("W040", "src/example.forge", "opaque guard", 3..6, "here");
        let mut out = Vec::new();
        diag.render_to(source, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("W040"), "output: {text}");
        assert!(text.contains("src/example.forge:1:"), "output: {text}");
        assert!(!text.contains('\x1b'), "output has ANSI: {text:?}");
    }
}
