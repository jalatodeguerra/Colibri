//! What the language server answers about one document, at the level of byte offsets and with
//! no protocol in it: the server turns positions and URIs around these functions, and
//! [`crate::Analysis`] hands them to a host as they are.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use colibri_syntax::{FileId, Severity};
use lsp_types::CompletionItem;

use crate::analysis::{Analysis, Overlay, Settings, analyze};
use crate::completion::{self, Env, Kind};
use crate::rename;
use crate::resolve::{DefKind, Resolution, Target};

/// A diagnostic of a file with its places as spans, before they are given a protocol.
pub struct Note {
    pub span: colibri_syntax::Span,
    pub severity: Severity,
    /// The message, with the hint after it.
    pub message: String,
    /// Unused code, shown faded.
    pub unnecessary: bool,
    /// A use of a deprecated name, shown struck through.
    pub deprecated: bool,
    pub related: Vec<(colibri_syntax::Span, String)>,
}

/// The diagnostics of `analysis` that are in `file`.
pub fn notes(analysis: &Analysis, file: FileId) -> Vec<Note> {
    analysis
        .diagnostics
        .iter()
        .filter(|d| d.span.file == file)
        .map(|d| {
            let mut message = d.message.clone();
            if let Some(hint) = &d.hint {
                message.push_str("\nhint: ");
                message.push_str(hint);
            }
            let warning = d.severity == Severity::Warning;
            Note {
                span: d.span,
                severity: d.severity,
                message,
                unnecessary: warning
                    && (d.message.starts_with("unused variable")
                        || d.message.starts_with("unused import")),
                deprecated: warning && is_deprecation_warning(&d.message),
                related: d.labels.clone(),
            }
        })
        .collect()
}

/// What hover shows: Markdown, and the bytes of the text it is about.
pub struct HoverText {
    pub markdown: String,
    pub start: usize,
    pub end: usize,
}

/// Hover at a byte offset of the file `path` of `analysis`.
pub fn hover(analysis: &Analysis, path: &Path, offset: usize) -> Option<HoverText> {
    let Some((file, fact)) = fact_at(analysis, path, offset) else {
        return type_hover(analysis, path, offset);
    };
    let byte_offset = clamp_offset(analysis.sources.text(file), offset) as u32;
    let mut value = format!("```colibri\n{}\n```", fact.text);
    if let Some(message) = fact.def.and_then(|d| analysis.insight.deprecation(d)) {
        value.push_str("\n\n**Deprecated**");
        if !message.is_empty() {
            value.push_str(&format!(": {message}"));
        }
    }
    if let Some(doc) = hover_doc(analysis, file, &fact, byte_offset) {
        value.push_str("\n\n---\n\n");
        value.push_str(&doc);
    }
    Some(HoverText {
        markdown: value,
        start: fact.span.start as usize,
        end: fact.span.end as usize,
    })
}

/// Where a name is defined.
pub struct Definition {
    pub file: FileId,
    pub path: PathBuf,
    pub start: usize,
    pub end: usize,
}

/// The definition of the name at a byte offset. Nothing for a standard module written in
/// Colibri (it is not a file anyone can open).
pub fn definition(analysis: &Analysis, path: &Path, offset: usize) -> Option<Definition> {
    let def = if let Some((_, fact)) = fact_at(analysis, path, offset)
        && let Some(def) = fact.def
    {
        def
    } else {
        let file = analysis.file_of(path)?;
        let byte_offset = clamp_offset(analysis.sources.text(file), offset) as u32;
        let res = analysis.resolved();
        let occ = &res.occs[rename::occ_at(res, file, byte_offset)?];
        let Target::Def(def) = occ.target else {
            return None;
        };
        def
    };
    if !analysis.sources.contains(def.file) || analysis.is_std_file(def.file) {
        return None;
    }
    Some(Definition {
        file: def.file,
        path: analysis.path_of(def.file),
        start: def.start as usize,
        end: def.end as usize,
    })
}

/// The fact at a byte offset of a file: the file and the fact.
fn fact_at(
    analysis: &Analysis,
    path: &Path,
    offset: usize,
) -> Option<(FileId, colibri_check::insight::Fact)> {
    let file = analysis.file_of(path)?;
    let text = analysis.sources.text(file);
    let (start, word) = word_at(text, offset);
    let fact = analysis.insight.at(file, start, word)?.clone();
    Some((file, fact))
}

/// Hover on a type name the checker has no fact for (one written in an annotation, such
/// as `kind: fs.Error`): what the name denotes.
fn type_hover(analysis: &Analysis, path: &Path, offset: usize) -> Option<HoverText> {
    let file = analysis.file_of(path)?;
    let offset = clamp_offset(analysis.sources.text(file), offset) as u32;
    let res = analysis.resolved();
    let occ = &res.occs[rename::occ_at(res, file, offset)?];
    let mut doc = None;
    let shown = match &occ.target {
        Target::Def(d) => {
            let info = res.defs.get(d)?;
            if info.kind != DefKind::Type {
                return None;
            }
            doc = analysis.doc_comment(*d);
            let items = analysis.program.files.get(info.module)?.items.iter();
            let keyword = items.filter_map(|top| match top {
                colibri_syntax::ast::TopLevel::Item(i) => Some(&i.kind),
                colibri_syntax::ast::TopLevel::Stmt(_) => None,
            });
            let mut word = "type";
            for kind in keyword {
                use colibri_syntax::ast::{ItemKind, StructKind};
                match kind {
                    ItemKind::Struct(s) if s.name.span == *d => {
                        word = if s.kind == StructKind::Class {
                            "class"
                        } else {
                            "struct"
                        };
                    }
                    ItemKind::Enum(e) if e.name.span == *d => word = "enum",
                    ItemKind::Interface(i) if i.name.span == *d => word = "interface",
                    _ => {}
                }
            }
            format!("{word} {}", info.name)
        }
        Target::External(name) => {
            let name = name.strip_prefix("std.").unwrap_or(name);
            let last = name.rsplit('.').next()?;
            if !last.chars().next()?.is_uppercase() {
                return None;
            }
            name.to_string()
        }
    };
    let span = occ.span;
    let mut markdown = format!("```colibri\n{shown}\n```");
    if let Some(doc) = doc {
        markdown.push_str("\n\n---\n\n");
        markdown.push_str(doc);
    }
    Some(HoverText {
        markdown,
        start: span.start as usize,
        end: span.end as usize,
    })
}

fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn lookup_std_doc(module: &str, key: &str) -> Option<&'static str> {
    colibri_std::docs(module)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, doc)| *doc)
}

fn std_doc_from_external(ext: &str) -> Option<&'static str> {
    let rest = ext.strip_prefix("std.")?;
    let (module, key) = rest.split_once('.')?;
    lookup_std_doc(module, key)
}

fn std_receiver_type(
    analysis: &Analysis,
    res: &Resolution,
    file: FileId,
    text: &str,
    offset: usize,
) -> Option<String> {
    let (word_start, _) = word_at(text, offset);
    let before_word = text[..word_start as usize].trim_end();
    let before_dot = before_word.strip_suffix('.')?;
    if before_dot.ends_with('.') {
        return None;
    }
    let receiver_end = before_dot.trim_end().len();
    if receiver_end > 0
        && let Some(occ_idx) = rename::occ_at(res, file, (receiver_end - 1) as u32)
    {
        match &res.occs[occ_idx].target {
            Target::External(ext) => {
                if let Some(rest) = ext.strip_prefix("std.") {
                    return Some(rest.to_string());
                }
            }
            Target::Def(decl) => {
                if let Some(ty) = analysis.insight.binding_type(*decl) {
                    let base = ty.trim_end_matches('?').split('[').next().unwrap_or(ty);
                    return Some(base.to_string());
                }
            }
        }
    }
    let recv_start = completion::receiver_start(text, receiver_end)?;
    let ty = analysis
        .insight
        .type_at(colibri_syntax::Span::new(
            file,
            recv_start as u32,
            receiver_end as u32,
        ))
        .or_else(|| {
            let raw = text.get(recv_start..receiver_end)?;
            let inner = raw.strip_prefix('(')?.strip_suffix(')')?;
            let lead = inner.len() - inner.trim_start().len();
            let s = recv_start + 1 + lead;
            let e = s + inner.trim().len();
            analysis
                .insight
                .type_at(colibri_syntax::Span::new(file, s as u32, e as u32))
        })
        .or_else(|| {
            let pos = receiver_end.checked_sub(1)?;
            let (ws, word) = word_at(text, pos);
            let fact = analysis.insight.at(file, ws, word)?;
            if fact.span.end as usize != receiver_end {
                return None;
            }
            Some(
                fact.text
                    .split_once(": ")
                    .map_or(fact.text.as_str(), |(_, t)| t),
            )
        })?;
    let base = ty.trim_end_matches('?').split('[').next().unwrap_or(ty);
    Some(base.to_string())
}

fn hover_doc(
    analysis: &Analysis,
    file: FileId,
    fact: &colibri_check::insight::Fact,
    offset: u32,
) -> Option<String> {
    if let Some(def) = fact.def {
        return analysis.doc_comment(def).map(str::to_string);
    }
    // Rust stdlib items have no source span (`fact.def` is `None`).
    // Ignore bare expression types unless it is a named item or module-level constant (`let ...`).
    if fact.name.is_none() && !fact.text.starts_with("let ") {
        return None;
    }
    let res = analysis.resolved();
    if let Some(occ_idx) = rename::occ_at(res, file, offset)
        && let Target::External(ext) = &res.occs[occ_idx].target
        && let Some(doc) = std_doc_from_external(ext)
    {
        return Some(doc.to_string());
    }
    if let Some(name) = &fact.name
        && !fact.text.starts_with("fn ")
        && !fact.text.starts_with("let ")
        && let Some((lhs, _)) = fact.text.split_once(": ")
        && let Some((module, rest)) = lhs.split_once('.')
        && rest.ends_with(&format!(".{name}"))
        && let Some(doc) = lookup_std_doc(module, rest)
    {
        return Some(doc.to_string());
    }
    if let Some(member) = &fact.name {
        let text = analysis.sources.text(file);
        if let Some(ty_name) = std_receiver_type(analysis, res, file, text, offset as usize)
            && let Some((module, ty)) = ty_name.split_once('.')
        {
            let key = format!("{ty}.{member}");
            if let Some(doc) = lookup_std_doc(module, &key) {
                return Some(doc.to_string());
            }
        }
    }
    None
}

/// The completions at a byte offset of `text`, the document `path`: `latest` is the analysis
/// of the document as it is, `good` the last one that had types, with its text, and `buffers`
/// the unsaved texts the program is read from (and nothing from the disk when `settings.sealed`).
pub fn completions(
    path: &Path,
    text: &str,
    offset: usize,
    latest: Option<&Analysis>,
    good: Option<(&str, &Analysis)>,
    buffers: &HashMap<PathBuf, Arc<str>>,
    settings: &Settings,
) -> Option<Vec<CompletionItem>> {
    let Some(ctx) = completion::context(text, offset) else {
        return Some(Vec::new());
    };
    let items = match &ctx.kind {
        Kind::Member {
            receiver,
            line_start,
        } => {
            // The file does not parse at the cursor: check it with the dot and the word
            // taken out, so that the receiver is an expression of its own.
            let repaired = completion::repair(text, &ctx)?;
            let mut buffers = buffers.clone();
            buffers.insert(path.to_path_buf(), Arc::from(repaired.as_str()));
            let overlay = if settings.sealed {
                Overlay::sealed(&buffers)
            } else {
                Overlay::new(&buffers)
            };
            let (analysis, _) = analyze(path, &overlay, settings);
            let env = Env {
                path,
                analysis: &analysis,
                text: &repaired,
                good,
            };
            completion::member_items(&env, *receiver, *line_start)
        }
        Kind::DotVariant | Kind::Ident => {
            let env = Env {
                path,
                analysis: latest?,
                text,
                good,
            };
            completion::ident_items(&env, offset, &ctx)
        }
    };
    Some(items)
}

/// The identifier around a byte offset: where it starts (or `offset` if there is none) and
/// the word.
pub fn word_at(text: &str, offset: usize) -> (u32, &str) {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word(*c))
        .last()
        .map_or(offset, |(i, _)| i);
    let end = text[offset..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(i, _)| offset + i);
    (start as u32, &text[start..end])
}

/// Whether `message` is the checker's warning about a use of a `@deprecated` item.
fn is_deprecation_warning(message: &str) -> bool {
    message.starts_with('`')
        && (message.ends_with("` is deprecated") || message.contains("` is deprecated: "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word_under_the_cursor() {
        let text = "let ab_1 = é+x";
        assert_eq!(word_at(text, 5), (4, "ab_1"));
        assert_eq!(word_at(text, 8), (4, "ab_1"));
        assert_eq!(word_at(text, 9), (9, ""));
        let e = text.find('é').unwrap();
        assert_eq!(word_at(text, e), (e as u32, "é"));
        assert_eq!(word_at(text, text.len()), (text.len() as u32 - 1, "x"));
    }
}
