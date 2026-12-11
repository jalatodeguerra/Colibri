//! Rendering of diagnostics for the terminal.

use std::collections::HashMap;
use std::fmt;

use ariadne::{Cache, Label, Report, ReportKind, Source};
use colibri_syntax::{Diagnostic, FileId, Severity, SourceMap, Span};

/// The sources of a report for ariadne, each one's line index built when a diagnostic first
/// shows it, and kept for the diagnostics after it: a report with many diagnostics reads each
/// file once, not once per diagnostic. Files are told apart by their id in the map, and
/// shown by name.
struct Files<'a> {
    map: &'a SourceMap,
    built: HashMap<u32, Source<&'a str>>,
}

impl<'a> Files<'a> {
    fn new(map: &'a SourceMap) -> Self {
        Files {
            map,
            built: HashMap::new(),
        }
    }
}

impl<'a> Cache<u32> for Files<'a> {
    type Storage = &'a str;

    fn fetch(&mut self, id: &u32) -> Result<&Source<&'a str>, impl fmt::Debug> {
        let map = self.map;
        Ok::<_, ()>(
            self.built
                .entry(*id)
                .or_insert_with(|| Source::from(map.text(FileId(*id)))),
        )
    }

    fn display<'b>(&self, id: &'b u32) -> Option<impl fmt::Display + 'b> {
        Some(self.map.name(FileId(*id)).to_string())
    }
}

/// Renders `diag` with source snippets, as plain text when `color` is false. Labels may point
/// into other files than the primary span (a cycle, "first defined here"); each file named is
/// shown with its own snippet.
pub fn render_diagnostic(diag: &Diagnostic, map: &SourceMap, color: bool) -> String {
    render_one(diag, map, &mut Files::new(map), color)
}

/// Every diagnostic of `diags` rendered one after the other (see [`render_diagnostic`]). The
/// sources are prepared once for all of them, so the time is in proportion to their number.
pub fn render_diagnostics<'d>(
    diags: impl IntoIterator<Item = &'d Diagnostic>,
    map: &SourceMap,
    color: bool,
) -> String {
    let mut files = Files::new(map);
    diags
        .into_iter()
        .map(|d| render_one(d, map, &mut files, color))
        .collect()
}

fn render_one(diag: &Diagnostic, map: &SourceMap, files: &mut Files<'_>, color: bool) -> String {
    let file = map.name(diag.span.file).to_string();
    let kind = match diag.severity {
        Severity::Error => ReportKind::Error,
        Severity::Warning => ReportKind::Warning,
    };
    let range = |s: Span| (s.file.0, s.start as usize..s.end as usize);
    let mut report = Report::build(kind, range(diag.span))
        .with_config(
            ariadne::Config::default()
                .with_color(color)
                // Spans are byte offsets; ariadne reads them as characters unless told.
                .with_index_type(ariadne::IndexType::Byte),
        )
        .with_message(&diag.message)
        .with_label(Label::new(range(diag.span)).with_message(&diag.message));
    // A label in a file the map does not have (the prelude, a host interface) cannot be shown
    // and is left out.
    for (span, text) in &diag.labels {
        if map.contains(span.file) {
            report = report.with_label(Label::new(range(*span)).with_message(text));
        }
    }
    if let Some(hint) = &diag.hint {
        report = report.with_help(hint);
    }
    if let Some(lint) = diag.lint {
        report = report.with_note(format!(
            "`@allow({lint})` on the item silences this warning"
        ));
    }
    let mut out = Vec::new();
    let written = report.finish().write(files, &mut out);
    if written.is_err() {
        return format!("{}: {}\n", file, diag.message);
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_without_panicking() {
        let mut map = SourceMap::new();
        let f = map.add_file("t.colibri", "let x = 1\nprint(y)\n");
        let at = |s, e| Span::new(f, s, e);
        let d = Diagnostic::error("unknown name `y`", at(16, 17))
            .with_label(at(4, 5), "`x` is defined here")
            .with_hint("did you mean `x`?");
        let text = render_diagnostic(&d, &map, false);
        assert!(text.contains("unknown name `y`"));
        assert!(text.contains("t.colibri"));
        assert!(text.contains("did you mean"));
    }

    /// The `file:line:col` heading and the snippet line of the report for the first `needle`.
    fn render_at(text: &str, needle: &str) -> String {
        let mut map = SourceMap::new();
        let f = map.add_file("m.colibri", text);
        let start = text.find(needle).unwrap();
        let d = Diagnostic::error(
            "bad",
            Span::new(f, start as u32, (start + needle.len()) as u32),
        );
        render_diagnostic(&d, &map, false)
    }

    #[test]
    fn columns_after_multibyte_text_are_characters() {
        for prefix in [
            "\u{e9}",
            "\u{4e2d}\u{6587}",
            "\u{1f600}",
            "a\u{e9}\u{1f600}z",
        ] {
            let line = format!("let a = \"{prefix}\" + BAD");
            let text = format!("fn main() {{\n{line}\n}}\n");
            let col = line.chars().count() - 2;
            let out = render_at(&text, "BAD");
            assert!(out.contains(&format!("m.colibri:2:{col}")), "{out}");
            assert!(out.contains(&line), "{out}");
        }
    }

    #[test]
    fn heading_column_and_snippet_with_many_multibyte_lines() {
        let mut text = String::new();
        for _ in 0..400 {
            text.push_str("let s = \"\u{e9}\u{4e2d}\u{1f600}\"\n");
        }
        text.push_str("let t = \"\u{e9}\" + BAD\n");
        let out = render_at(&text, "BAD");
        // `BAD` is the 15th character of its line (1-based).
        assert!(out.contains("m.colibri:401:15"), "{out}");
        assert!(out.contains("let t = \"\u{e9}\" + BAD"), "{out}");
    }
}
