//! The AST to [`Doc`] printer: the formatting rules themselves.
//!
//! Comments are not in the AST. The printer owns the list of comments found by
//! [`super::comments::scan`] and hands them out in source order as it builds the document:
//! before the element that follows them (`take_leading`), at the end of the line of the element
//! they trail (`take_trailing`), or before a closing bracket (`dangling`).

mod expr;
mod item;
mod pat;
mod stmt;

use super::comments::{Comment, Tok, scan};
use super::doc::{Doc, broken_group, concat, group, if_break, indent, join, render, shared, text};
use crate::ast::*;
use crate::{Span, TokenKind};

/// The line width.
pub(crate) const WIDTH: usize = 100;

pub(crate) fn format_file(src: &str, file: &File) -> String {
    let (toks, comments) = scan(src);
    let mut f = Fmt {
        src,
        toks,
        comments,
        next: 0,
        taken_end: 0,
        last_elem_end: 0,
    };
    let mut seq = Seq::new(None);
    let count = file.items.len();
    for (i, top) in file.items.iter().enumerate() {
        let last = i + 1 == count;
        let next_dot =
            matches!(file.items.get(i + 1), Some(TopLevel::Stmt(s)) if stmt_starts_with_dot(s));
        match top {
            TopLevel::Item(item) => {
                f.seq_push(&mut seq, item.span.start, item.span.end, |f| {
                    let doc = f.item(item);
                    semi_if(doc, !last && (item_open_end(item) || next_dot))
                });
            }
            TopLevel::Stmt(stmt) => {
                f.seq_push(&mut seq, stmt.span.start, stmt.span.end, |f| {
                    let doc = f.stmt(stmt);
                    semi_if(doc, !last && (stmt_open_end(stmt) || next_dot))
                });
            }
        }
    }
    let dangling = f.dangling(src.len() as u32, seq.last_end);
    seq.parts.push(dangling);
    let mut out = render(&concat(seq.parts), WIDTH);
    out.truncate(out.trim_end().len());
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Elements of a block, a file or a declaration body, with their separators.
struct Seq {
    /// Separators and elements, ready to place after the opening brace.
    parts: Vec<Doc>,
    /// Each element on its own (with its comments).
    elems: Vec<Doc>,
    /// Where the previous element (or its trailing comment) ended.
    last_end: Option<u32>,
    /// Comments on the line of the opening brace.
    open_comments: Doc,
    /// Written on one line, without comments: may stay on one line.
    one_line: bool,
}

impl Seq {
    fn new(open_comments: Option<Doc>) -> Seq {
        Seq {
            parts: Vec::new(),
            elems: Vec::new(),
            last_end: None,
            open_comments: open_comments.unwrap_or(Doc::Nil),
            one_line: false,
        }
    }
}

/// How a bracketed list is written.
#[derive(Clone, Copy)]
struct ListSpec {
    open: &'static str,
    close: &'static str,
    /// Spaces inside the brackets when printed flat (`{ a, b }`).
    pad: bool,
    /// The trailing comma is part of the syntax (one-element tuples).
    force_comma: bool,
    /// A broken list ends with a comma (the default). A condition in `@when(..)` takes none.
    trailing_comma: bool,
}

const PAREN: ListSpec = ListSpec {
    open: "(",
    close: ")",
    pad: false,
    force_comma: false,
    trailing_comma: true,
};
const BRACKET: ListSpec = ListSpec {
    open: "[",
    close: "]",
    pad: false,
    force_comma: false,
    trailing_comma: true,
};
const BRACE: ListSpec = ListSpec {
    open: "{",
    close: "}",
    pad: false,
    force_comma: false,
    trailing_comma: true,
};
const PADDED_BRACE: ListSpec = ListSpec {
    open: "{",
    close: "}",
    pad: true,
    force_comma: false,
    trailing_comma: true,
};

struct ListParts {
    doc: Doc,
    magic: bool,
    dangling: bool,
}

struct Fmt<'a> {
    src: &'a str,
    toks: Vec<Tok>,
    comments: Vec<Comment>,
    /// Index of the next comment nobody has printed.
    next: usize,
    /// End of the last comment handed out.
    taken_end: u32,
    /// Where the last list element (with its trailing comments) ended.
    last_elem_end: u32,
}

fn semi_if(doc: Doc, yes: bool) -> Doc {
    if yes {
        concat(vec![doc, text(";")])
    } else {
        doc
    }
}

fn is_nil(doc: &Doc) -> bool {
    match doc {
        Doc::Nil => true,
        Doc::Concat(parts) => parts.iter().all(is_nil),
        _ => false,
    }
}

/// `dangling` (comments before a `}` with nothing else in the block) with its line suffixes as
/// plain text, so they are printed at the indentation of their own line.
fn alone_in_braces(dangling: Doc) -> Doc {
    match dangling {
        Doc::LineSuffix(s) => concat(vec![text(s.trim_start().to_string()), Doc::BreakParent]),
        Doc::Concat(parts) => concat(parts.into_iter().map(alone_in_braces).collect()),
        other => other,
    }
}

fn line_suffix(c: &Comment) -> Doc {
    let suffix = Doc::LineSuffix(format!(" {}", c.text));
    if c.block {
        suffix
    } else {
        concat(vec![suffix, Doc::BreakParent])
    }
}

/// Whether an expression ends in an open range (`a..`). A line break after `..` does not end a
/// statement, so such a statement keeps a `;` (or, in a `match`, a `,`).
fn open_end(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Range { end: None, .. } => true,
        ExprKind::Range { end: Some(x), .. } => open_end(x),
        ExprKind::Binary { rhs, .. } | ExprKind::Or { rhs, .. } => open_end(rhs),
        ExprKind::Unary { expr, .. } | ExprKind::Go(expr) => open_end(expr),
        ExprKind::Closure(c) => matches!(&*c.body, FnBody::Expr(b) if open_end(b)),
        ExprKind::OrHandler { handler, .. } => match (handler.stmts.as_slice(), &handler.tail) {
            ([only], None) if handler.span == only.span => stmt_open_end(only),
            ([], Some(tail)) if handler.span == tail.span => open_end(tail),
            _ => false,
        },
        _ => false,
    }
}

fn stmt_open_end(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Let(l) => open_end(&l.init),
        StmtKind::Assign { value, .. } => open_end(value),
        StmtKind::Expr(e) => open_end(e),
        StmtKind::Return(Some(e)) => open_end(e),
        StmtKind::Break { value: Some(e), .. } => open_end(e),
        StmtKind::Defer(inner) => stmt_open_end(inner),
        _ => false,
    }
}

/// Whether an expression starts with `.name` (not `.Name`), the shorthand of a variant. A line
/// that starts so continues the line before (`a` and then `.b()` is the call `a.b()`), so the
/// statement before it keeps its `;` (`a; .b()` is two statements).
pub(super) fn starts_with_dot(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::DotVariant { name, .. } => !name.name.starts_with(char::is_uppercase),
        ExprKind::Call { callee: x, .. }
        | ExprKind::Field { base: x, .. }
        | ExprKind::TupleIndex { base: x, .. }
        | ExprKind::Index { base: x, .. }
        | ExprKind::Try(x)
        | ExprKind::Cast { expr: x, .. }
        | ExprKind::Binary { lhs: x, .. }
        | ExprKind::Or { lhs: x, .. }
        | ExprKind::OrHandler { lhs: x, .. }
        | ExprKind::Range { start: Some(x), .. } => starts_with_dot(x),
        _ => false,
    }
}

/// [`starts_with_dot`] for the first expression of a statement.
pub(super) fn stmt_starts_with_dot(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Expr(e) | StmtKind::Assign { target: e, .. } => starts_with_dot(e),
        _ => false,
    }
}

fn item_open_end(item: &Item) -> bool {
    match &item.kind {
        ItemKind::Binding(l) => open_end(&l.init),
        ItemKind::Fn(FnDecl {
            body: Some(FnBody::Expr(e)),
            ..
        }) => open_end(e),
        _ => false,
    }
}

impl<'a> Fmt<'a> {
    // ---- source and token helpers ----

    fn sl(&self, a: u32, b: u32) -> &'a str {
        if a >= b {
            return "";
        }
        &self.src[a as usize..b as usize]
    }

    fn slice(&self, span: Span) -> &'a str {
        self.sl(span.start, span.end)
    }

    /// Index of the first token that starts at or after `pos`.
    fn tok_from(&self, pos: u32) -> usize {
        self.toks.partition_point(|t| t.start < pos)
    }

    fn find_close(&self, open: u32) -> Option<u32> {
        let mut depth = 0i32;
        for tok in &self.toks[self.tok_from(open)..] {
            match tok.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(tok.start);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_open(&self, close: u32) -> u32 {
        let mut depth = 0i32;
        let end = self.tok_from(close) + 1;
        for tok in self.toks[..end.min(self.toks.len())].iter().rev() {
            match tok.kind {
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return tok.start;
                    }
                }
                _ => {}
            }
        }
        close
    }

    /// The bracket of `kind` that is the first token at or after `pos`: (open, close).
    fn bracket_after(&self, pos: u32, kind: &TokenKind) -> Option<(u32, u32)> {
        let tok = self.toks.get(self.tok_from(pos))?;
        if tok.kind != *kind {
            return None;
        }
        Some((tok.start, self.find_close(tok.start)?))
    }

    /// Whether the list closed at `close` has a trailing comma followed by a line break (the
    /// "magic trailing comma": such a list stays one element per line).
    fn magic(&self, close: u32) -> bool {
        let i = self.tok_from(close);
        if i == 0 || self.toks.get(i).is_none_or(|t| t.start != close) {
            return false;
        }
        let comma = &self.toks[i - 1];
        comma.kind == TokenKind::Comma && self.sl(comma.end, close).contains('\n')
    }

    fn only_separators(&self, a: u32, b: u32) -> bool {
        self.toks[self.tok_from(a)..]
            .iter()
            .take_while(|t| t.start < b)
            .all(|t| matches!(t.kind, TokenKind::Comma | TokenKind::Semi))
    }

    /// Whether a line break (or the end of the file) comes before the next token after `pos`.
    fn ends_line(&self, pos: u32) -> bool {
        match self.toks.get(self.tok_from(pos)) {
            Some(tok) => self.sl(pos, tok.start).contains('\n'),
            None => true,
        }
    }

    fn gap_blank(&self, a: u32, b: u32) -> bool {
        self.sl(a, b).matches('\n').count() >= 2
    }

    fn has_comment_between(&self, open: u32, close: u32) -> bool {
        let i = self.comments.partition_point(|c| c.start <= open);
        self.comments.get(i).is_some_and(|c| c.start < close)
    }

    /// Whether a comment between `a` and `b` is not at the end of the line of `a`: a comment
    /// that trails the element ending at `a` does not separate it from what follows.
    fn has_own_line_comment_between(&self, a: u32, b: u32) -> bool {
        let i = self.comments.partition_point(|c| c.start <= a);
        self.comments[i..]
            .iter()
            .take_while(|c| c.start < b)
            .any(|c| c.own_line || c.doc || self.sl(a, c.start).contains('\n'))
    }

    // ---- comments ----

    fn next_before(&self, pos: u32) -> Option<&Comment> {
        self.comments.get(self.next).filter(|c| c.start < pos)
    }

    fn take(&mut self) -> Comment {
        let c = self.comments[self.next].clone();
        self.next += 1;
        self.taken_end = self.taken_end.max(c.end);
        c
    }

    /// The comments before `pos`, each on its own line (or inline, for short block comments);
    /// the document that follows continues after them. The flag says one is on its own line.
    fn take_leading_ex(&mut self, pos: u32) -> (Doc, bool) {
        let (suffixes, lines, own) = self.take_leading_parts(pos);
        (concat(vec![suffixes, lines]), own)
    }

    /// Like `take_leading_ex`, with the comments that go to the end of the line (placed before
    /// a line break) apart from those that go on lines of their own.
    fn take_leading_parts(&mut self, pos: u32) -> (Doc, Doc, bool) {
        let mut parts = Vec::new();
        let mut suffixes = Vec::new();
        let mut own = false;
        while self.next_before(pos).is_some() {
            let c = self.take();
            let following = self.next_before(pos).map_or(pos, |n| n.start);
            let gap = self.sl(c.end, following);
            if c.block && !c.text.contains('\n') && !gap.contains('\n') {
                parts.push(text(c.text));
                parts.push(text(" "));
            } else if c.own_line || c.doc {
                own = true;
                parts.push(text(c.text));
                parts.push(Doc::HardLine);
                if gap.matches('\n').count() >= 2 {
                    parts.push(Doc::HardLine);
                }
            } else {
                suffixes.push(line_suffix(&c));
            }
        }
        (concat(suffixes), concat(parts), own)
    }

    fn take_leading(&mut self, pos: u32) -> Doc {
        self.take_leading_ex(pos).0
    }

    /// Comments on the same line as the element that ended at `end`.
    fn take_trailing(&mut self, end: u32) -> Doc {
        let mut parts = Vec::new();
        let mut cursor = end;
        while let Some(c) = self.comments.get(self.next) {
            if c.own_line
                || c.doc
                || !self.only_separators(cursor, c.start)
                || !self.ends_line(c.end)
            {
                break;
            }
            let c = self.take();
            cursor = c.end;
            parts.push(line_suffix(&c));
        }
        concat(parts)
    }

    /// Comments inside an element that nothing printed: moved to the end of its line.
    fn flush_inside(&mut self, end: u32) -> Doc {
        let mut parts = Vec::new();
        while self.next_before(end).is_some() {
            let c = self.take();
            parts.push(line_suffix(&c));
        }
        concat(parts)
    }

    /// The comments before the closing bracket at `close`. `last_end` is where the previous
    /// element ended (`None` when this is the first thing in the body).
    fn dangling(&mut self, close: u32, last_end: Option<u32>) -> Doc {
        let mut parts = Vec::new();
        let mut prev = last_end;
        while self.next_before(close).is_some() {
            let c = self.take();
            if c.own_line || c.doc {
                if let Some(p) = prev {
                    if self.sl(p, c.start).contains('\n') {
                        parts.push(Doc::HardLine);
                        if self.gap_blank(p, c.start) {
                            parts.push(Doc::HardLine);
                        }
                    } else {
                        parts.push(text(" "));
                    }
                }
                parts.push(text(c.text.clone()));
                parts.push(Doc::BreakParent);
            } else if c.block
                && !c.text.contains('\n')
                && prev.is_some_and(|p| !self.sl(p, c.start).contains('\n'))
                && !self.ends_line(c.end)
            {
                // `f(a /* c */)`: a block comment between the last element and the closing
                // bracket on the same line stays there.
                parts.push(text(format!(" {}", c.text)));
            } else {
                parts.push(line_suffix(&c));
            }
            prev = Some(c.end);
        }
        concat(parts)
    }

    /// An element of a list: its leading and trailing comments around `build`.
    fn element(&mut self, start: u32, end: u32, build: impl FnOnce(&mut Self) -> Doc) -> Doc {
        let lead = self.take_leading(start);
        let doc = build(self);
        let inside = self.flush_inside(end);
        let trail = self.take_trailing(end);
        self.last_elem_end = end.max(self.taken_end);
        concat(vec![lead, doc, inside, trail])
    }

    // ---- sequences (blocks, files, declaration bodies) ----

    fn new_seq(&mut self, open: u32, close: u32) -> Seq {
        let one_line =
            !self.sl(open, close).contains('\n') && !self.has_comment_between(open, close);
        let open_comments = self.take_trailing(open + 1);
        let mut seq = Seq::new(Some(open_comments));
        seq.one_line = one_line;
        seq
    }

    fn seq_push(
        &mut self,
        seq: &mut Seq,
        start: u32,
        end: u32,
        build: impl FnOnce(&mut Self) -> Doc,
    ) {
        if let Some(prev) = seq.last_end {
            let group_start = self
                .comments
                .get(self.next)
                .filter(|c| c.start < start)
                .map_or(start, |c| c.start);
            seq.parts.push(Doc::HardLine);
            if self.gap_blank(prev, group_start) {
                seq.parts.push(Doc::HardLine);
            }
        }
        let elem = shared(self.element(start, end, build));
        seq.parts.push(elem.clone());
        seq.elems.push(elem);
        seq.last_end = Some(end.max(self.taken_end));
    }

    /// `{ .. }` around a finished sequence. `one_element` allows `{ x }` on one line for a
    /// single element; `many` allows `{ a, b }` for declaration bodies.
    fn seq_braces(&mut self, seq: Seq, close: u32, many: bool) -> Doc {
        self.seq_braces_pair(seq, close, many).0
    }

    /// `seq_braces`, and for a block that may stay on one line its one-line and expanded forms.
    fn seq_braces_pair(&mut self, seq: Seq, close: u32, many: bool) -> (Doc, Option<(Doc, Doc)>) {
        let mut dangling = self.dangling(close, seq.last_end);
        if seq.elems.is_empty() && is_nil(&seq.open_comments) {
            // Comments alone in the braces go on their own line: a line suffix would be
            // flushed after the indentation and sit one space too far right.
            dangling = alone_in_braces(dangling);
        }
        let quiet = is_nil(&dangling) && is_nil(&seq.open_comments);
        if seq.elems.is_empty() && quiet {
            return (text("{}"), None);
        }
        let one_line = seq.one_line && quiet && !seq.elems.is_empty();
        let single = if one_line && seq.elems.len() == 1 && !many {
            Some(seq.elems[0].clone())
        } else {
            None
        };
        let flat_many = if one_line && many {
            Some(join(&text(", "), seq.elems.clone()))
        } else {
            None
        };
        let mut body = seq.parts;
        body.push(dangling);
        let expanded = if body.iter().all(is_nil) {
            // Only a comment after the `{`.
            concat(vec![text("{"), seq.open_comments, Doc::HardLine, text("}")])
        } else {
            concat(vec![
                text("{"),
                seq.open_comments,
                indent(concat(vec![Doc::HardLine, concat(body)])),
                Doc::HardLine,
                text("}"),
            ])
        };
        if let Some(elem) = single {
            let pair = (!elem.forced())
                .then(|| (concat(vec![text("{ "), elem.clone(), text(" }")]), expanded));
            let doc = group(concat(vec![
                text("{"),
                indent(concat(vec![Doc::Line, elem])),
                Doc::Line,
                text("}"),
            ]));
            return (doc, pair);
        }
        if let Some(flat) = flat_many {
            let first = concat(vec![text("{ "), flat, text(" }")]);
            return (Doc::Either(Box::new(first), Box::new(expanded)), None);
        }
        (expanded, None)
    }

    // ---- lists ----

    fn open_comments(&mut self, close: u32) -> Doc {
        let open = self.find_open(close);
        self.take_trailing(open + 1)
    }

    fn list_parts(
        &mut self,
        spec: ListSpec,
        close: u32,
        open_comments: Doc,
        items: Vec<Doc>,
    ) -> ListParts {
        let last_end = if items.is_empty() {
            None
        } else {
            Some(self.last_elem_end)
        };
        let dangling = self.dangling(close, last_end);
        let magic = self.magic(close);
        let has_dangling = !is_nil(&dangling);
        if items.is_empty() && !has_dangling {
            return ListParts {
                doc: concat(vec![text(spec.open), open_comments, text(spec.close)]),
                magic,
                dangling: false,
            };
        }
        let edge = if spec.pad { Doc::Line } else { Doc::SoftLine };
        let comma = if items.is_empty() {
            Doc::Nil
        } else if spec.force_comma {
            text(",")
        } else if !spec.trailing_comma {
            Doc::Nil
        } else {
            if_break(text(","), Doc::Nil)
        };
        let sep = concat(vec![text(","), Doc::Line]);
        let inner = concat(vec![
            text(spec.open),
            open_comments,
            indent(concat(vec![
                edge.clone(),
                join(&sep, items),
                comma,
                dangling,
            ])),
            edge,
            text(spec.close),
        ]);
        let doc = if magic {
            broken_group(inner)
        } else {
            group(inner)
        };
        ListParts {
            doc,
            magic,
            dangling: has_dangling,
        }
    }

    /// A list literal of simple items (`is_simple_item`) that does not use the magic trailing
    /// comma: on one line if it fits, else as many items per line as fit, a trailing comma and
    /// the `]` on its own line. `widths` are the widths of the items.
    fn filled_list(&mut self, close: u32, items: Vec<Doc>, widths: &[usize]) -> Doc {
        let last_end = if items.is_empty() {
            None
        } else {
            Some(self.last_elem_end)
        };
        let dangling = self.dangling(close, last_end);
        if !is_nil(&dangling) || items.is_empty() {
            return group(concat(vec![
                text("["),
                indent(concat(vec![
                    Doc::SoftLine,
                    join(&concat(vec![text(","), Doc::Line]), items),
                    if_break(text(","), Doc::Nil),
                    dangling,
                ])),
                Doc::SoftLine,
                text("]"),
            ]));
        }
        let mut body = Vec::new();
        let count = items.len();
        for (i, item) in items.into_iter().enumerate() {
            body.push(item);
            if i + 1 < count {
                // The next item and the comma after it must fit on the line.
                body.push(text(","));
                body.push(Doc::FillSep(widths[i + 1] + 1));
            }
        }
        group(concat(vec![
            text("["),
            indent(concat(vec![
                Doc::SoftLine,
                concat(body),
                if_break(text(","), Doc::Nil),
            ])),
            Doc::SoftLine,
            text("]"),
        ]))
    }

    fn list(&mut self, spec: ListSpec, close: u32, items: Vec<Doc>, open_comments: Doc) -> Doc {
        self.list_parts(spec, close, open_comments, items).doc
    }

    fn empty_parens(&mut self, close: u32) -> Doc {
        let open_c = self.open_comments(close);
        let dangling = alone_in_braces(self.dangling(close, None));
        if is_nil(&open_c) && is_nil(&dangling) {
            return text("()");
        }
        if is_nil(&dangling) {
            return concat(vec![text("("), open_c, Doc::HardLine, text(")")]);
        }
        group(concat(vec![
            text("("),
            open_c,
            indent(concat(vec![Doc::SoftLine, dangling])),
            Doc::SoftLine,
            text(")"),
        ]))
    }
}
