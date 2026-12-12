//! Shared front-end types for Colibri: source files, spans, diagnostics, the
//! lexer, the AST and the parser.
#![forbid(unsafe_code)]

pub mod ast;
pub mod ast_dump;
mod diagnostic;
pub mod fmt;
mod lexer;
mod parser;
mod source;
mod terminate;
mod token;

pub use diagnostic::{Diagnostic, Severity};
pub use fmt::format_source;
pub use lexer::lex;
pub use parser::{expr_to_type, parse_file, parse_interface_file};
pub use source::{FileId, SourceMap, Span};
pub use terminate::insert_terminators;
pub use token::{StrLit, StrPart, Token, TokenKind};

/// Lexes `src` and applies the statement termination rules (DESIGN §3.2):
/// the stream the parser consumes.
pub fn tokenize(file: FileId, src: &str) -> (Vec<Token>, Vec<Diagnostic>) {
    let (tokens, diagnostics) = lex(file, src);
    (insert_terminators(tokens), diagnostics)
}

/// The text of an interpolation hole with the escaped quotes of its string literals made plain:
/// in `"x {f(\"k\")}"` the hole is `f(\"k\")`, which reads as `f("k")`. Each `\"` becomes a
/// quote and a space, the space on the outside of the string (before an opening quote, after a
/// closing one), so every offset stays where it was. Only the `\"` pairs the lexer's hole scan
/// took for a string with escaped quotes are rewritten; a `\"` inside a plain nested string
/// (`f("x\"y")`) or a char literal (`'\"'`) is an ordinary escape and stays.
fn hole_quotes(file: FileId, text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("\\\"") {
        return std::borrow::Cow::Borrowed(text);
    }
    let offsets = lexer::escaped_quote_offsets(file, text);
    if offsets.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, at) in offsets.into_iter().enumerate() {
        out.push_str(&text[last..at]);
        out.push_str(if i % 2 == 0 { " \"" } else { "\" " });
        last = at + 2;
    }
    out.push_str(&text[last..]);
    std::borrow::Cow::Owned(out)
}

/// Lexes the part of `src` covered by `range` (an interpolation hole) and
/// applies the termination rules. Spans stay absolute: they point into `src`,
/// not into the slice.
pub fn tokenize_range(file: FileId, src: &str, range: Span) -> (Vec<Token>, Vec<Diagnostic>) {
    let base = range.start;
    let slice = &src[range.start as usize..range.end as usize];
    let plain = hole_quotes(file, slice);
    let (mut tokens, mut diagnostics) = tokenize(file, &plain);
    let shift = |s: &mut Span| {
        s.start += base;
        s.end += base;
    };
    for token in &mut tokens {
        shift(&mut token.span);
        if let TokenKind::Str(lit) = &mut token.kind {
            for part in &mut lit.parts {
                if let StrPart::Interp { expr, .. } = part {
                    shift(expr);
                }
            }
        }
    }
    for diagnostic in &mut diagnostics {
        shift(&mut diagnostic.span);
        for (span, _) in &mut diagnostic.labels {
            shift(span);
        }
    }
    (tokens, diagnostics)
}
