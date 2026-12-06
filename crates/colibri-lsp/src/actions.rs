//! `textDocument/codeAction`: quick fixes for compiler warnings.

use std::collections::HashMap;

use colibri_syntax::{FileId, Severity};
use lsp_types::{
    CodeAction, CodeActionContext, CodeActionKind, CodeActionOrCommand, CodeActionResponse,
    Diagnostic, DiagnosticSeverity, Range, TextEdit, Uri, WorkspaceEdit,
};

use crate::analysis::Analysis;

/// Quick fixes for diagnostics in `file` overlapping `range`.
pub fn code_actions(
    analysis: &Analysis,
    file: FileId,
    uri: &Uri,
    range: Range,
    context: &CodeActionContext,
) -> CodeActionResponse {
    if let Some(only) = &context.only {
        // A kind in `only` allows itself and the kinds below it (`quickfix.x` is below `quickfix`,
        // so `quickfix` allows a quick fix, and `q` or `quickfix.x` does not).
        let allows_quickfix = only.iter().any(|k| {
            let s = k.as_str();
            s.is_empty() || s == CodeActionKind::QUICKFIX.as_str()
        });
        if !allows_quickfix {
            return Vec::new();
        }
    }

    let text = analysis.sources.text(file);
    let index = analysis.line_index(file);
    let mut out = Vec::new();

    for d in analysis
        .diagnostics
        .iter()
        .filter(|d| d.span.file == file && d.severity == Severity::Warning)
    {
        let diag_range = index.range(d.span.start as usize, d.span.end as usize);
        if !ranges_overlap(diag_range, range) {
            continue;
        }
        let Some((title, edits)) = quick_fix_for(text, &index, d.span, &d.message, diag_range)
        else {
            continue;
        };

        let mut message = d.message.clone();
        if let Some(hint) = &d.hint {
            message.push_str("\nhint: ");
            message.push_str(hint);
        }
        let lsp_diag = Diagnostic {
            range: diag_range,
            severity: Some(DiagnosticSeverity::WARNING),
            source: Some("colibri".to_string()),
            message,
            ..Diagnostic::default()
        };

        #[allow(clippy::mutable_key_type)]
        let mut changes = HashMap::new();
        changes.insert(uri.clone(), edits);

        out.push(CodeActionOrCommand::CodeAction(CodeAction {
            title,
            kind: Some(CodeActionKind::QUICKFIX),
            diagnostics: Some(vec![lsp_diag]),
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                ..WorkspaceEdit::default()
            }),
            is_preferred: Some(true),
            ..CodeAction::default()
        }));
    }

    out
}

fn quick_fix_for(
    text: &str,
    index: &crate::convert::LineIndex<'_>,
    span: colibri_syntax::Span,
    message: &str,
    diag_range: Range,
) -> Option<(String, Vec<TextEdit>)> {
    if let Some(name) = message
        .strip_prefix("unused variable `")
        .and_then(|s| s.strip_suffix('`'))
        && !name.is_empty()
        && text.get(span.start as usize..span.end as usize) == Some(name)
    {
        return Some((
            format!("Prefix `{name}` with `_`"),
            vec![TextEdit::new(
                Range::new(diag_range.start, diag_range.start),
                "_".to_string(),
            )],
        ));
    }

    if message.starts_with("unused `mut`:")
        && let Some(mut_start) = find_mut_before(text, span.start as usize)
    {
        let edit_range = index.range(mut_start, span.start as usize);
        return Some((
            "Remove `mut`".to_string(),
            vec![TextEdit::new(edit_range, String::new())],
        ));
    }

    if message.starts_with("unused `Result`") {
        // The body of a `match` arm (`1 => f()`) is not a statement: `let` needs a block there.
        let in_arm_body = text
            .get(..span.start as usize)
            .is_some_and(|before| before.trim_end().ends_with("=>"));
        let edits = if in_arm_body {
            vec![
                TextEdit::new(
                    Range::new(diag_range.start, diag_range.start),
                    "{ let _ = ".to_string(),
                ),
                TextEdit::new(Range::new(diag_range.end, diag_range.end), " }".to_string()),
            ]
        } else {
            vec![TextEdit::new(
                Range::new(diag_range.start, diag_range.start),
                "let _ = ".to_string(),
            )]
        };
        return Some(("Ignore with `let _ = ...`".to_string(), edits));
    }

    None
}

/// Finds the byte start of the `mut` keyword immediately preceding `ident_start`.
fn find_mut_before(text: &str, ident_start: usize) -> Option<usize> {
    let before = text.get(..ident_start)?.trim_end();
    let pre = before.strip_suffix("mut")?;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    if pre.chars().next_back().is_some_and(is_word) {
        return None;
    }
    Some(pre.len())
}

fn ranges_overlap(a: Range, b: Range) -> bool {
    !(a.end < b.start || b.end < a.start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::LineIndex;
    use colibri_syntax::{FileId, Span};
    use lsp_types::Position;

    #[test]
    fn quick_fixes_compute_expected_edits() {
        let text = "let mut x = 1\nlet y = 2\nwork()\n";
        let index = LineIndex::new(text);

        // Unused variable `y`
        let y_start = text.find('y').unwrap();
        let y_span = Span::new(FileId(0), y_start as u32, (y_start + 1) as u32);
        let y_range = index.range(y_start, y_start + 1);
        let (title, edits) =
            quick_fix_for(text, &index, y_span, "unused variable `y`", y_range).unwrap();
        let [edit] = &edits[..] else {
            panic!("one edit")
        };
        assert_eq!(title, "Prefix `y` with `_`");
        assert_eq!(edit.new_text, "_");
        assert_eq!(edit.range, Range::new(y_range.start, y_range.start));

        // Unused `mut` on `x`
        let x_start = text.find('x').unwrap();
        let x_span = Span::new(FileId(0), x_start as u32, (x_start + 1) as u32);
        let x_range = index.range(x_start, x_start + 1);
        let (title, edits) = quick_fix_for(
            text,
            &index,
            x_span,
            "unused `mut`: `x` is never assigned to or changed",
            x_range,
        )
        .unwrap();
        let [edit] = &edits[..] else {
            panic!("one edit")
        };
        assert_eq!(title, "Remove `mut`");
        assert_eq!(edit.new_text, "");
        assert_eq!(
            edit.range,
            Range::new(Position::new(0, 4), Position::new(0, 8))
        );

        // Unused `Result` on `work()`
        let w_start = text.find("work()").unwrap();
        let w_span = Span::new(FileId(0), w_start as u32, (w_start + 6) as u32);
        let w_range = index.range(w_start, w_start + 6);
        let (title, edits) = quick_fix_for(
            text,
            &index,
            w_span,
            "unused `Result`; handle it with `?`, `or`, `match`, or `let _ = ...`",
            w_range,
        )
        .unwrap();
        let [edit] = &edits[..] else {
            panic!("one edit")
        };
        assert_eq!(title, "Ignore with `let _ = ...`");
        assert_eq!(edit.new_text, "let _ = ");
        assert_eq!(edit.range, Range::new(w_range.start, w_range.start));
    }
}
