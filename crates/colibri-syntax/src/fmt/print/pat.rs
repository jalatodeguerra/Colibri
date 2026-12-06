//! Formatting types and patterns.

use super::super::doc::{Doc, concat, join, text};
use super::{BRACKET, Fmt, ListSpec, PADDED_BRACE, PAREN};
use crate::TokenKind;
use crate::ast::*;

impl<'a> Fmt<'a> {
    // ---- types ----

    pub(super) fn ty(&mut self, t: &TypeExpr) -> Doc {
        match &t.kind {
            TypeKind::Named { path, args } => {
                let names: Vec<&str> = path.iter().map(|s| s.name.as_str()).collect();
                let mut parts = vec![text(names.join("."))];
                if !args.is_empty() {
                    let after = path.last().map_or(t.span.start, |s| s.span.end);
                    if let Some((_, close)) = self.bracket_after(after, &TokenKind::LBracket) {
                        let open_c = self.open_comments(close);
                        let items = args
                            .iter()
                            .map(|a| self.element(a.span.start, a.span.end, |f| f.ty(a)))
                            .collect();
                        parts.push(self.list(BRACKET, close, items, open_c));
                    }
                }
                concat(parts)
            }
            TypeKind::Optional(inner) => {
                let doc = self.ty(inner);
                if matches!(inner.kind, TypeKind::Fn { .. } | TypeKind::Weak(_)) {
                    concat(vec![text("("), doc, text(")?")])
                } else {
                    concat(vec![doc, text("?")])
                }
            }
            TypeKind::Weak(inner) => concat(vec![text("weak "), self.ty(inner)]),
            TypeKind::Tuple(items) => {
                let close = t.span.end.saturating_sub(1);
                if items.is_empty() {
                    return self.empty_parens(close);
                }
                let open_c = self.open_comments(close);
                let docs = items
                    .iter()
                    .map(|a| self.element(a.span.start, a.span.end, |f| f.ty(a)))
                    .collect();
                let spec = ListSpec {
                    force_comma: items.len() == 1,
                    ..PAREN
                };
                self.list(spec, close, docs, open_c)
            }
            TypeKind::Array { elem, len } => concat(vec![
                text("["),
                self.ty(elem),
                text("; "),
                self.expr(len),
                text("]"),
            ]),
            TypeKind::Fn { params, ret } => {
                let mut parts = vec![text("fn")];
                if let Some((_, close)) = self.bracket_after(t.span.start + 2, &TokenKind::LParen) {
                    let open_c = self.open_comments(close);
                    let items = params
                        .iter()
                        .map(|a| self.element(a.span.start, a.span.end, |f| f.ty(a)))
                        .collect();
                    parts.push(self.list(PAREN, close, items, open_c));
                } else {
                    parts.push(text("()"));
                }
                if let Some(ret) = ret {
                    parts.push(text(" -> "));
                    parts.push(self.ty(ret));
                }
                concat(parts)
            }
            TypeKind::Never => text("!"),
            TypeKind::Error => text(self.slice(t.span)),
        }
    }

    // ---- patterns ----

    fn path(path: &PatPath) -> Doc {
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.as_str()).collect();
        let dot = if path.leading_dot { "." } else { "" };
        text(format!("{dot}{}", names.join(".")))
    }

    pub(super) fn pat(&mut self, p: &Pat) -> Doc {
        match &p.kind {
            PatKind::Wild => text("_"),
            PatKind::Ident(id) => text(id.name.clone()),
            PatKind::Lit(l) => text(self.slice(l.span)),
            PatKind::Range { lo, hi, inclusive } => {
                let lo = lo.as_ref().map_or("", |l| self.slice(l.span));
                let hi = hi.as_ref().map_or("", |l| self.slice(l.span));
                text(format!("{lo}{}{hi}", if *inclusive { "..=" } else { ".." }))
            }
            PatKind::Variant { path, args, rest } => {
                let mut parts = vec![Self::path(path)];
                if let Some(args) = args {
                    let close = p.span.end.saturating_sub(1);
                    let open_c = self.open_comments(close);
                    let mut items: Vec<Doc> = args
                        .iter()
                        .map(|a| {
                            self.element(a.span.start, a.span.end, |f| {
                                let pat = f.pat(&a.pat);
                                match &a.name {
                                    Some(n) => concat(vec![text(format!("{}: ", n.name)), pat]),
                                    None => pat,
                                }
                            })
                        })
                        .collect();
                    if *rest {
                        let min_start = args
                            .last()
                            .map_or_else(|| self.find_open(close) + 1, |a| a.span.end);
                        let dots = self.toks[self.tok_from(min_start)..]
                            .iter()
                            .take_while(|t| t.start < close)
                            .find(|t| t.kind == TokenKind::DotDot)
                            .map(|t| (t.start, t.end));
                        let doc = match dots {
                            Some((s, e)) => self.element(s, e, |_| text("..")),
                            None => text(".."),
                        };
                        items.push(doc);
                    }
                    parts.push(self.list(PAREN, close, items, open_c));
                }
                concat(parts)
            }
            PatKind::Some(inner) => concat(vec![text("some("), self.pat(inner), text(")")]),
            PatKind::None => text("none"),
            PatKind::Ok(inner) => concat(vec![text("ok("), self.pat(inner), text(")")]),
            PatKind::Err(inner) => concat(vec![text("err("), self.pat(inner), text(")")]),
            PatKind::Tuple(items) => {
                let close = p.span.end.saturating_sub(1);
                if items.is_empty() {
                    return self.empty_parens(close);
                }
                let open_c = self.open_comments(close);
                let docs = items
                    .iter()
                    .map(|a| self.element(a.span.start, a.span.end, |f| f.pat(a)))
                    .collect();
                let spec = ListSpec {
                    force_comma: items.len() == 1,
                    ..PAREN
                };
                self.list(spec, close, docs, open_c)
            }
            PatKind::Struct { path, fields, rest } => {
                let close = p.span.end.saturating_sub(1);
                let open_c = self.open_comments(close);
                let mut items: Vec<Doc> = fields
                    .iter()
                    .map(|fp| {
                        let end = fp.pat.span.end.max(fp.name.span.end);
                        self.element(fp.name.span.start, end, |f| {
                            if fp.shorthand {
                                text(fp.name.name.clone())
                            } else {
                                concat(vec![text(format!("{}: ", fp.name.name)), f.pat(&fp.pat)])
                            }
                        })
                    })
                    .collect();
                if *rest {
                    let min_start = fields.last().map_or_else(
                        || self.find_open(close) + 1,
                        |fp| fp.pat.span.end.max(fp.name.span.end),
                    );
                    let dots = self.toks[self.tok_from(min_start)..]
                        .iter()
                        .take_while(|t| t.start < close)
                        .find(|t| t.kind == TokenKind::DotDot)
                        .map(|t| (t.start, t.end));
                    let doc = match dots {
                        Some((s, e)) => self.element(s, e, |_| text("..")),
                        None => text(".."),
                    };
                    items.push(doc);
                }
                let list = self.list(PADDED_BRACE, close, items, open_c);
                concat(vec![Self::path(path), text(" "), list])
            }
            PatKind::Or(alts) => {
                let docs = alts
                    .iter()
                    .map(|a| {
                        let doc = self.pat(a);
                        if matches!(a.kind, PatKind::Bind { .. } | PatKind::Or(_)) {
                            concat(vec![text("("), doc, text(")")])
                        } else {
                            doc
                        }
                    })
                    .collect();
                join(&text(" | "), docs)
            }
            PatKind::Bind { pat, name } => {
                concat(vec![self.pat(pat), text(format!(" as {}", name.name))])
            }
            PatKind::Error => text(self.slice(p.span)),
        }
    }
}
