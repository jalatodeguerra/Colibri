//! Patterns (DESIGN §8.2).

use super::{PResult, Parser};
use crate::ast::*;
use crate::{Diagnostic, Span, StrPart, TokenKind};

enum FieldOrRest {
    Field(FieldPat),
    Rest(Span),
}

enum VariantArgOrRest {
    Arg(VariantPatArg),
    Rest(Span),
}

impl Parser<'_> {
    pub(crate) fn make_pat(&mut self, start: u32, kind: PatKind) -> Pat {
        Pat {
            id: self.id(),
            span: self.span_from(start),
            kind,
        }
    }

    /// A full pattern: or-patterns with an optional `as name` binding.
    ///
    /// TODO(design): `a | b as n` binds the whole or-pattern; DESIGN only
    /// shows `Move(d) as cmd`.
    pub(crate) fn parse_pat(&mut self) -> PResult<Pat> {
        let start = self.start();
        let mut pat = self.parse_pat_or()?;
        let saved_depth = self.depth;
        while self.at(&TokenKind::As) {
            if self.depth >= super::MAX_DEPTH {
                self.depth = saved_depth;
                let diag = Diagnostic::error("this is nested too deeply", self.found_span())
                    .with_hint("split the code into smaller pieces");
                return self.fail(diag);
            }
            self.depth += 1;
            self.bump();
            let name = match self.expect_ident("a name after `as`") {
                Ok(name) => name,
                Err(err) => {
                    self.depth = saved_depth;
                    return Err(err);
                }
            };
            pat = self.make_pat(
                start,
                PatKind::Bind {
                    pat: Box::new(pat),
                    name,
                },
            );
        }
        self.depth = saved_depth;
        Ok(pat)
    }

    fn parse_pat_or(&mut self) -> PResult<Pat> {
        let start = self.start();
        let first = self.parse_pat_primary()?;
        if !self.at(&TokenKind::Pipe) {
            return Ok(first);
        }
        let mut alternatives = vec![first];
        while self.eat(&TokenKind::Pipe) {
            alternatives.push(self.parse_pat_primary()?);
        }
        Ok(self.make_pat(start, PatKind::Or(alternatives)))
    }

    fn parse_pat_primary(&mut self) -> PResult<Pat> {
        self.nested(|p| p.parse_pat_primary_inner())
    }

    fn parse_pat_primary_inner(&mut self) -> PResult<Pat> {
        let start = self.start();
        match self.kind().clone() {
            TokenKind::Underscore => {
                self.bump();
                Ok(self.make_pat(start, PatKind::Wild))
            }
            TokenKind::None => {
                self.bump();
                Ok(self.make_pat(start, PatKind::None))
            }
            TokenKind::Some | TokenKind::Ok | TokenKind::Err => self.parse_wrapper_pat(),
            TokenKind::Minus
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Char(_)
            | TokenKind::Str(_)
            | TokenKind::True
            | TokenKind::False => self.parse_lit_or_range_pat(),
            TokenKind::DotDot | TokenKind::DotDotEq => self.parse_lit_or_range_pat(),
            TokenKind::LParen => self.parse_tuple_pat(),
            TokenKind::Dot | TokenKind::Ident(_) => self.parse_path_pat(),
            TokenKind::Mut => {
                let message = format!("expected a pattern, found {}", self.describe());
                let diag = Diagnostic::error(message, self.found_span()).with_hint(
                    "a pattern cannot mark a single binding `mut` (`if let`, `while let` and \
                     `match` patterns cannot be `mut`): bind the value, then write \
                     `let mut x = x`; in a `let`, `let mut` covers the whole pattern",
                );
                self.fail(diag)
            }
            _ => self.unexpected("a pattern"),
        }
    }

    /// `some(p)`, `ok(p)`, `err(p)`
    fn parse_wrapper_pat(&mut self) -> PResult<Pat> {
        let start = self.start();
        let word_span = self.tok().span;
        let word = self.bump().kind;
        if !self.at(&TokenKind::LParen) {
            let text = word.fixed_text().unwrap_or_default();
            let diag = Diagnostic::error(
                format!(
                    "`{text}` is reserved (`ok`, `err` and `some` are keywords of `Option` and `Result`) and cannot be used as a name"
                ),
                word_span,
            )
            .with_hint(match text {
                "some" => "`some` belongs to `Option`, where it is written `some(value)`; pick another name, such as `some_value`".to_string(),
                _ => format!(
                    "`{text}` belongs to `Result`, where it is written `{text}(value)`; pick another name, such as `{text}_value`"
                ),
            });
            return self.fail(diag);
        }
        self.bump();
        let inner = Box::new(self.parse_pat()?);
        self.eat(&TokenKind::Comma);
        self.expect(&TokenKind::RParen)?;
        let kind = match word {
            TokenKind::Some => PatKind::Some(inner),
            TokenKind::Ok => PatKind::Ok(inner),
            _ => PatKind::Err(inner),
        };
        Ok(self.make_pat(start, kind))
    }

    fn parse_tuple_pat(&mut self) -> PResult<Pat> {
        let start = self.start();
        self.bump();
        let mut items = Vec::new();
        let mut trailing_comma = false;
        while !self.at(&TokenKind::RParen) {
            items.push(self.parse_pat()?);
            trailing_comma = self.eat(&TokenKind::Comma);
            if !trailing_comma {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        if items.len() == 1 && !trailing_comma {
            // `(p)` is just `p`.
            let mut only = items.remove(0);
            only.span = self.span_from(start);
            return Ok(only);
        }
        Ok(self.make_pat(start, PatKind::Tuple(items)))
    }

    /// A literal (possibly negative) in a pattern.
    fn parse_pat_lit(&mut self) -> PResult<PatLit> {
        let start = self.start();
        let neg = self.eat(&TokenKind::Minus);
        let token = self.tok().clone();
        let lit = match token.kind {
            TokenKind::Int(n) => Lit::Int(n),
            TokenKind::Float(x) => Lit::Float(x),
            TokenKind::Char(c) if !neg => Lit::Char(c),
            TokenKind::True if !neg => Lit::Bool(true),
            TokenKind::False if !neg => Lit::Bool(false),
            TokenKind::Str(ref s) if !neg => {
                let mut text = String::new();
                for part in &s.parts {
                    match part {
                        StrPart::Lit(t) => text.push_str(t),
                        StrPart::Interp { .. } => {
                            let diag = Diagnostic::error(
                                "a string pattern cannot contain `{...}` holes",
                                token.span,
                            );
                            return self.fail(diag);
                        }
                    }
                }
                Lit::Str(text)
            }
            _ => return self.unexpected("a literal"),
        };
        self.bump();
        Ok(PatLit {
            span: self.span_from(start),
            neg,
            lit,
        })
    }

    /// A literal pattern, or a range `lo..hi`, `lo..=hi`, `lo..`, `..hi`.
    fn parse_lit_or_range_pat(&mut self) -> PResult<Pat> {
        let start = self.start();
        let lo = if matches!(self.kind(), TokenKind::DotDot | TokenKind::DotDotEq) {
            None
        } else {
            Some(self.parse_pat_lit()?)
        };
        if !matches!(self.kind(), TokenKind::DotDot | TokenKind::DotDotEq) {
            let lit = lo.unwrap_or_else(|| unreachable!("a missing lower bound needs `..`"));
            return Ok(self.make_pat(start, PatKind::Lit(lit)));
        }
        let inclusive = self.bump().kind == TokenKind::DotDotEq;
        let hi = if matches!(
            self.kind(),
            TokenKind::Minus
                | TokenKind::Int(_)
                | TokenKind::Float(_)
                | TokenKind::Char(_)
                | TokenKind::Str(_)
        ) {
            Some(self.parse_pat_lit()?)
        } else {
            None
        };
        // `..=` ends at its upper bound; with none it would say "up to and including nothing",
        // and a bare `..=` would quietly match everything like `_`.
        if inclusive && hi.is_none() {
            return self.unexpected("an upper bound after `..=`");
        }
        Ok(self.make_pat(start, PatKind::Range { lo, hi, inclusive }))
    }

    /// `x`, `Circle`, `Shape.Circle`, `.Circle`, with optional `(args)` or
    /// `{ fields }`.
    fn parse_path_pat(&mut self) -> PResult<Pat> {
        let start = self.start();
        let leading_dot = self.eat(&TokenKind::Dot);
        let mut segments = vec![self.expect_ident("a name")?];
        while self.at(&TokenKind::Dot) && matches!(self.nth(1), TokenKind::Ident(_)) {
            self.bump();
            segments.push(self.expect_ident("a name")?);
        }
        let path = PatPath {
            leading_dot,
            segments,
        };
        if self.eat(&TokenKind::LParen) {
            let items = self.parse_comma_list(&TokenKind::RParen, |p| p.parse_variant_pat_arg())?;
            let mut args = Vec::new();
            let mut rest_at: Option<(usize, Span)> = None;
            let count = items.len();
            for (i, item) in items.into_iter().enumerate() {
                match item {
                    VariantArgOrRest::Arg(a) => args.push(a),
                    VariantArgOrRest::Rest(dots) => {
                        if rest_at.is_some() {
                            self.report(Diagnostic::error(
                                "a variant pattern takes only one `..`",
                                dots,
                            ));
                        } else {
                            rest_at = Some((i, dots));
                        }
                    }
                }
            }
            if let Some((i, dots)) = rest_at
                && i + 1 != count
                && args.len() + 1 == count
            {
                self.report(
                    Diagnostic::error("`..` must be the last item of a variant pattern", dots)
                        .with_hint("move `..` to the end of the parentheses: `Variant(x, ..)`"),
                );
            }
            let kind = PatKind::Variant {
                path,
                args: Some(args),
                rest: rest_at.is_some(),
            };
            return Ok(self.make_pat(start, kind));
        }
        if self.at(&TokenKind::LBrace) {
            let items = self.parse_braced("fields", |p| p.parse_field_pat())?;
            let mut fields = Vec::new();
            let mut rest_at: Option<(usize, Span)> = None;
            let count = items.len();
            for (i, item) in items.into_iter().enumerate() {
                match item {
                    FieldOrRest::Field(f) => fields.push(f),
                    FieldOrRest::Rest(dots) => {
                        if rest_at.is_some() {
                            self.report(Diagnostic::error(
                                "a struct pattern takes only one `..`",
                                dots,
                            ));
                        } else {
                            rest_at = Some((i, dots));
                        }
                    }
                }
            }
            if let Some((i, dots)) = rest_at
                && i + 1 != count
                && fields.len() + 1 == count
            {
                self.report(
                    Diagnostic::error("`..` must be the last item of a struct pattern", dots)
                        .with_hint("move `..` to the end of the braces: `Point { x, .. }`"),
                );
            }
            let kind = PatKind::Struct {
                path,
                fields,
                rest: rest_at.is_some(),
            };
            return Ok(self.make_pat(start, kind));
        }
        if !path.leading_dot && path.segments.len() == 1 {
            let name = path
                .segments
                .into_iter()
                .next()
                .unwrap_or_else(|| unreachable!());
            return Ok(self.make_pat(start, PatKind::Ident(name)));
        }
        Ok(self.make_pat(
            start,
            PatKind::Variant {
                path,
                args: None,
                rest: false,
            },
        ))
    }

    /// `pat`, `name: pat` or `..` in an enum variant pattern.
    fn parse_variant_pat_arg(&mut self) -> PResult<VariantArgOrRest> {
        if self.at(&TokenKind::DotDot)
            && !matches!(
                self.nth(1),
                TokenKind::Minus
                    | TokenKind::Int(_)
                    | TokenKind::Float(_)
                    | TokenKind::Char(_)
                    | TokenKind::Str(_)
            )
        {
            let span = self.bump().span;
            return Ok(VariantArgOrRest::Rest(span));
        }
        if super::is_field_ident(self.kind()) && *self.nth(1) == TokenKind::Colon {
            let name = self.expect_field_ident("a field name")?;
            self.bump();
            let pat = self.parse_pat()?;
            let span = name.span.to(pat.span);
            return Ok(VariantArgOrRest::Arg(VariantPatArg {
                name: Some(name),
                pat,
                span,
            }));
        }
        let pat = self.parse_pat()?;
        let span = pat.span;
        Ok(VariantArgOrRest::Arg(VariantPatArg {
            name: None,
            pat,
            span,
        }))
    }

    /// `x`, `x: pat` or `..` in a struct pattern.
    fn parse_field_pat(&mut self) -> PResult<FieldOrRest> {
        if self.at(&TokenKind::DotDot) {
            let span = self.bump().span;
            return Ok(FieldOrRest::Rest(span));
        }
        let start = self.start();
        let name = self.expect_field_ident("a field name")?;
        if self.eat(&TokenKind::Colon) {
            let pat = self.parse_pat()?;
            Ok(FieldOrRest::Field(FieldPat {
                name,
                shorthand: false,
                pat,
            }))
        } else {
            if matches!(name.name.as_str(), "ok" | "err" | "some" | "none") {
                let diag = Diagnostic::error(
                    format!(
                        "`{}` cannot be used as a shorthand field pattern",
                        name.name
                    ),
                    name.span,
                )
                .with_hint(format!(
                    "`{}` is reserved as a variable name; write `{}: pat`",
                    name.name, name.name
                ));
                return self.fail(diag);
            }
            let pat = self.make_pat(start, PatKind::Ident(name.clone()));
            Ok(FieldOrRest::Field(FieldPat {
                name,
                shorthand: true,
                pat,
            }))
        }
    }
}
