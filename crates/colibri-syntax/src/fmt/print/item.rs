//! Formatting top-level items, attributes, declarations, and function signatures.

use super::super::doc::{Doc, concat, join, text, unit};
use super::{BRACE, BRACKET, Fmt, ListSpec, PAREN};
use crate::TokenKind;
use crate::ast::*;

impl<'a> Fmt<'a> {
    pub(super) fn item(&mut self, item: &Item) -> Doc {
        let mut parts = Vec::new();
        for (i, attr) in item.attrs.iter().enumerate() {
            if i > 0 {
                parts.push(self.take_leading(attr.span.start));
            }
            parts.push(self.attr(attr));
            parts.push(self.take_trailing(attr.span.end));
            parts.push(Doc::HardLine);
        }
        if let Some(last) = item.attrs.last()
            && let Some(tok) = self.toks.get(self.tok_from(last.span.end))
        {
            let pos = tok.start;
            parts.push(self.take_leading(pos));
        }
        if item.public {
            parts.push(text("pub "));
        }
        parts.push(self.item_kind(item));
        concat(parts)
    }

    fn attr(&mut self, attr: &Attr) -> Doc {
        let mut parts = vec![text(format!("@{}", attr.name.name))];
        if !attr.args.is_empty() {
            let close = attr.span.end.saturating_sub(1);
            let open_c = self.open_comments(close);
            let items = attr
                .args
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    // A block comment after an argument stays there: `@rename("y" /* c */)`.
                    let limit = attr.args.get(i + 1).map_or(close, |n| n.span.start);
                    self.element(a.span.start, a.span.end, |f| {
                        let arg = f.expr(a);
                        concat(vec![arg, f.inline_blocks(limit)])
                    })
                })
                .collect();
            // A condition takes no trailing comma, even when a comment breaks the list.
            let spec = ListSpec {
                trailing_comma: attr.name.name != "when",
                ..PAREN
            };
            parts.push(self.list(spec, close, items, open_c));
        }
        concat(parts)
    }

    /// Single-line block comments before `limit` that follow what was just printed, kept on
    /// that line (` /* c */`).
    fn inline_blocks(&mut self, limit: u32) -> Doc {
        let mut parts = Vec::new();
        while let Some(c) = self.next_before(limit) {
            if !(c.block && !c.text.contains('\n') && !c.own_line && !c.doc) {
                break;
            }
            let c = self.take();
            parts.push(text(" "));
            parts.push(text(c.text));
        }
        concat(parts)
    }

    /// What comes between an attribute of a field and `next` (the next attribute or the rest of
    /// the field): a space when nothing is there, comments kept where they were written, and
    /// when one belongs to the attribute's line (a `// why`, or one on a line of its own) the
    /// field continues on a new line.
    fn after_field_attr(&mut self, next: u32) -> Doc {
        let mut comments = Vec::new();
        while self.next_before(next).is_some() {
            let c = self.take();
            let following = self.next_before(next).map_or(next, |n| n.start);
            let line_end = self.sl(c.end, following).contains('\n');
            comments.push((c, line_end));
        }
        if comments.is_empty() {
            return text(" ");
        }
        let inline = comments.iter().all(|(c, line_end)| {
            c.block && !c.text.contains('\n') && !c.own_line && !c.doc && !line_end
        });
        let mut parts = Vec::new();
        if inline {
            for (c, _) in comments {
                parts.push(text(" "));
                parts.push(text(c.text));
            }
            parts.push(text(" "));
        } else {
            for (c, _) in comments {
                if c.own_line || c.doc {
                    parts.push(Doc::HardLine);
                } else {
                    parts.push(text(" "));
                }
                parts.push(text(c.text));
            }
            parts.push(Doc::HardLine);
        }
        concat(parts)
    }

    /// A string token at or after `from`, as written.
    fn string_after(&self, from: u32) -> String {
        self.toks[self.tok_from(from)..]
            .iter()
            .find(|t| matches!(t.kind, TokenKind::Str(_)))
            .map_or_else(String::new, |t| self.sl(t.start, t.end).to_string())
    }

    fn item_kind(&mut self, item: &Item) -> Doc {
        let close = item.span.end.saturating_sub(1);
        match &item.kind {
            ItemKind::Fn(decl) => self.fn_decl(decl),
            ItemKind::Struct(s) => {
                let kw = if s.kind == StructKind::Class {
                    "class"
                } else {
                    "struct"
                };
                let mut parts = vec![text(format!("{kw} {}", s.name.name))];
                parts.push(self.generics(s.name.span.end, &s.generics));
                parts.push(text(" "));
                let open = self.find_open(close);
                let mut seq = self.new_seq(open, close);
                for field in &s.fields {
                    self.seq_push(&mut seq, field.span.start, field.span.end, |f| {
                        f.field(field)
                    });
                }
                parts.push(self.seq_braces(seq, close, true));
                concat(parts)
            }
            ItemKind::Enum(e) => {
                let mut parts = vec![text(format!("enum {}", e.name.name))];
                parts.push(self.generics(e.name.span.end, &e.generics));
                parts.push(text(" "));
                let open = self.find_open(close);
                let mut seq = self.new_seq(open, close);
                for variant in &e.variants {
                    self.seq_push(&mut seq, variant.span.start, variant.span.end, |f| {
                        f.variant(variant)
                    });
                }
                parts.push(self.seq_braces(seq, close, true));
                concat(parts)
            }
            ItemKind::Interface(i) => {
                let mut parts = vec![text(format!("interface {}", i.name.name))];
                parts.push(self.generics(i.name.span.end, &i.generics));
                parts.push(text(" "));
                parts.push(self.members(&i.items, close));
                concat(parts)
            }
            ItemKind::Impl(i) => {
                let mut parts = vec![text("impl")];
                let after_kw = self.toks[self.tok_from(item.span.start)..]
                    .iter()
                    .find(|t| t.kind == TokenKind::Impl)
                    .map_or(item.span.start, |t| t.end);
                parts.push(self.generics(after_kw, &i.generics));
                parts.push(text(" "));
                if let Some(iface) = &i.interface {
                    parts.push(self.ty(iface));
                    parts.push(text(" for "));
                }
                parts.push(self.ty(&i.target));
                parts.push(text(" "));
                parts.push(self.members(&i.items, close));
                concat(parts)
            }
            ItemKind::TypeAlias(t) => {
                let mut parts = vec![text(format!("type {}", t.name.name))];
                parts.push(self.generics(t.name.span.end, &t.generics));
                parts.push(text(" = "));
                parts.push(self.ty(&t.ty));
                concat(parts)
            }
            ItemKind::Binding(l) => self.let_stmt(l),
            ItemKind::Import(i) => self.import(i, close),
            ItemKind::Extern(e) => {
                let from = item.attrs.last().map_or(item.span.start, |a| a.span.end);
                let mut parts = vec![text(format!("extern {} ", self.string_after(from)))];
                parts.push(self.members(&e.items, close));
                concat(parts)
            }
            ItemKind::Test(t) => {
                let from = item.attrs.last().map_or(item.span.start, |a| a.span.end);
                let mut parts = vec![text(format!("test {} ", self.string_after(from)))];
                parts.push(self.block(&t.body));
                concat(parts)
            }
            ItemKind::Error => text(self.slice(item.span)),
        }
    }

    /// The `fn` members of an `interface`, `impl` or `extern` block.
    fn members(&mut self, items: &[Item], close: u32) -> Doc {
        let open = self.find_open(close);
        let mut seq = self.new_seq(open, close);
        for item in items {
            self.seq_push(&mut seq, item.span.start, item.span.end, |f| f.item(item));
        }
        seq.one_line = false;
        self.seq_braces(seq, close, false)
    }

    fn field(&mut self, field: &Field) -> Doc {
        let mut parts = Vec::new();
        // Attributes stay on the field's line: `@rename("id") user_id: int`.
        for (i, attr) in field.attrs.iter().enumerate() {
            parts.push(self.attr(attr));
            let next = field
                .attrs
                .get(i + 1)
                .map(|a| a.span.start)
                .or_else(|| self.toks.get(self.tok_from(attr.span.end)).map(|t| t.start))
                .unwrap_or(attr.span.end);
            parts.push(self.after_field_attr(next));
        }
        if field.public {
            parts.push(text("pub "));
        }
        parts.push(text(format!("{}: ", field.name.name)));
        parts.push(self.ty(&field.ty));
        if let Some(default) = &field.default {
            parts.push(text(" = "));
            parts.push(self.expr(default));
        }
        concat(parts)
    }

    fn variant(&mut self, variant: &Variant) -> Doc {
        let mut parts = vec![text(variant.name.name.clone())];
        let close = variant.span.end.saturating_sub(1);
        match &variant.payload {
            VariantPayload::Unit => {}
            VariantPayload::Positional(types) => {
                let open_c = self.open_comments(close);
                let items = types
                    .iter()
                    .map(|t| self.element(t.span.start, t.span.end, |f| f.ty(t)))
                    .collect();
                parts.push(self.list(PAREN, close, items, open_c));
            }
            VariantPayload::Named(fields) => {
                let open_c = self.open_comments(close);
                let items = fields
                    .iter()
                    .map(|field| {
                        let span = field.name.span.to(field.ty.span);
                        self.element(span.start, span.end, |f| {
                            concat(vec![
                                text(format!("{}: ", field.name.name)),
                                f.ty(&field.ty),
                            ])
                        })
                    })
                    .collect();
                parts.push(self.list(PAREN, close, items, open_c));
            }
        }
        concat(parts)
    }

    fn import(&mut self, import: &Import, close: u32) -> Doc {
        let path: Vec<&str> = import.path.iter().map(|s| s.name.as_str()).collect();
        let mut parts = vec![text(format!("import {}", path.join(".")))];
        match &import.kind {
            ImportKind::Plain => {}
            ImportKind::Alias(alias) => parts.push(text(format!(" as {}", alias.name))),
            ImportKind::Names(names) => {
                parts.push(text("."));
                let open_c = self.open_comments(close);
                let items = names
                    .iter()
                    .map(|n| {
                        let end = n.alias.as_ref().map_or(n.name.span.end, |a| a.span.end);
                        self.element(n.name.span.start, end, |_| match &n.alias {
                            Some(a) => text(format!("{} as {}", n.name.name, a.name)),
                            None => text(n.name.name.clone()),
                        })
                    })
                    .collect();
                parts.push(self.list(BRACE, close, items, open_c));
            }
        }
        concat(parts)
    }

    /// `[T: A + B, U]` after a name that ends at `after`, if the source has one.
    fn generics(&mut self, after: u32, params: &[GenericParam]) -> Doc {
        let Some((_, close)) = self.bracket_after(after, &TokenKind::LBracket) else {
            return Doc::Nil;
        };
        if params.is_empty() {
            return Doc::Nil;
        }
        let open_c = self.open_comments(close);
        let items = params
            .iter()
            .map(|p| {
                let end = p
                    .default
                    .as_ref()
                    .or(p.bounds.last())
                    .map_or(p.name.span.end, |b| b.span.end);
                self.element(p.name.span.start, end, |f| f.generic_param(p))
            })
            .collect();
        self.list(BRACKET, close, items, open_c)
    }

    fn generic_param(&mut self, p: &GenericParam) -> Doc {
        let mut parts = vec![text(p.name.name.clone())];
        if !p.bounds.is_empty() {
            parts.push(text(": "));
            let bounds = p.bounds.iter().map(|b| self.ty(b)).collect();
            parts.push(join(&text(" + "), bounds));
        }
        if let Some(default) = &p.default {
            parts.push(text(" = "));
            parts.push(self.ty(default));
        }
        concat(parts)
    }

    fn fn_decl(&mut self, decl: &FnDecl) -> Doc {
        let mut parts = vec![text(format!("fn {}", decl.name.name))];
        parts.push(self.generics(decl.name.span.end, &decl.generics));
        // The parameter list is the first `(` after the name and its generics.
        let mut pos = decl.name.span.end;
        if let Some((_, close)) = self.bracket_after(pos, &TokenKind::LBracket) {
            pos = close + 1;
        }
        let params = self
            .bracket_after(pos, &TokenKind::LParen)
            .map(|(_, close)| self.params(decl.receiver.as_ref(), &decl.params, close));
        parts.push(params.unwrap_or_else(|| text("()")));
        if let Some(ret) = &decl.ret {
            parts.push(text(" -> "));
            // Measured flat by the parameter list, which therefore breaks before the type.
            parts.push(unit(self.ty(ret)));
        }
        match &decl.body {
            Some(FnBody::Block(b)) => {
                parts.push(text(" "));
                parts.push(self.block(b));
            }
            Some(FnBody::Expr(e)) => {
                parts.push(text(" => "));
                parts.push(self.expr(e));
            }
            None => {}
        }
        concat(parts)
    }

    pub(super) fn params(
        &mut self,
        receiver: Option<&Receiver>,
        params: &[Param],
        close: u32,
    ) -> Doc {
        let open_c = self.open_comments(close);
        let mut items = Vec::new();
        if let Some(r) = receiver {
            items.push(self.element(r.span.start, r.span.end, |_| {
                text(if r.mutable { "mut self" } else { "self" })
            }));
        }
        for p in params {
            items.push(self.element(p.span.start, p.span.end, |f| f.param(p)));
        }
        self.list(PAREN, close, items, open_c)
    }

    fn param(&mut self, p: &Param) -> Doc {
        let mut parts = Vec::new();
        if p.mutable {
            parts.push(text("mut "));
        }
        parts.push(text(p.name.name.clone()));
        if let Some(ty) = &p.ty {
            parts.push(text(": "));
            parts.push(self.ty(ty));
        }
        if let Some(default) = &p.default {
            parts.push(text(" = "));
            parts.push(self.expr(default));
        }
        concat(parts)
    }
}
